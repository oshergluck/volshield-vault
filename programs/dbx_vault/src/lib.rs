//! VolShield Directional Basket (vDBX) — a Pacifica-WRAPPED, NAV-priced fund vault on Solana.
//!
//! ⚠️  UNAUDITED SCAFFOLD — NOT FOR MAINNET. Tokenizing a leveraged, actively-managed strategy is almost
//!     certainly a SECURITY (an investment contract / fund share). Do NOT deploy or issue tokens without
//!     (1) legal/regulatory counsel and (2) a professional smart-contract audit. This code implements the
//!     architecture only.
//!
//! Model: the on-chain vault is a thin wrapper around the off-chain directional-basket strategy that runs on
//! Pacifica. Deposited USDC is held in an on-chain redemption BUFFER and swept by the authority into the
//! Pacifica STRATEGY account (the real backing). NAV (strategy equity + buffer + pending) ÷ shares is pushed
//! on-chain by a signed PUBLISHER. Mint/redeem are FORWARD-PRICED (settled at a NAV struck AFTER the request)
//! so chain-watching bots cannot front-run a known price. Mitigations: fee, per-epoch cap, freshness gate, TWAP.
use anchor_lang::prelude::*;
use anchor_spl::token::{self, Burn, Mint, MintTo, Token, TokenAccount, Transfer};
use anchor_spl::metadata::{create_metadata_accounts_v3, mpl_token_metadata::types::DataV2, CreateMetadataAccountsV3, Metadata};

declare_id!("HLR2shTDi5YDxMgzZXbMdP3mDEhFgarD39QpjUWnfstJ");

const NAV_SCALE: u128 = 1_000_000; // NAV fixed-point: 1_000_000 == $1.000000 per share (USDC is 6 dp)
const BPS: u64 = 10_000;
const TWAP_LEN: usize = 16; // ring buffer → median NAV used at settlement (resists a single manipulated tick)
const MIN_CAP_SHARES: u64 = 1_000_000_000; // floor so a tiny/zero AUM doesn't make the per-epoch cap unusable
const SECONDS_PER_YEAR: i64 = 31_536_000; // for pro-rating the annual management fee

#[program]
pub mod dbx_vault {
    use super::*;

    /// One-time setup. `share_mint` authority MUST be the vault PDA. `buffer` is the vault's USDC token account.
    pub fn initialize(ctx: Context<Initialize>, fee_bps: u16, max_stale_secs: i64, cap_per_epoch_bps: u16) -> Result<()> {
        require!(fee_bps <= 500 && cap_per_epoch_bps <= 10_000 && max_stale_secs > 0, VErr::BadParams);
        require!(ctx.accounts.share_mint.decimals == ctx.accounts.usdc_mint.decimals, VErr::BadParams); // NAV math assumes equal dp
        let v = &mut ctx.accounts.vault;
        v.authority = ctx.accounts.authority.key();
        v.usdc_mint = ctx.accounts.usdc_mint.key();
        v.share_mint = ctx.accounts.share_mint.key();
        v.buffer = ctx.accounts.buffer.key();
        v.strategy_wallet = ctx.accounts.strategy_wallet.key(); // owner of the Pacifica deposit wallet
        v.fee_bps = fee_bps;
        v.max_stale_secs = max_stale_secs;
        v.cap_per_epoch_bps = cap_per_epoch_bps;
        v.total_shares = 0;
        v.epoch_minted = 0;
        v.epoch_redeemed = 0;
        v.current_epoch = 0;
        v.paused = false;
        v.bump = ctx.bumps.vault;
        // operator fees: off by default; configured via set_fee_config. HWM starts at inception NAV.
        v.mgmt_fee_bps = 0;
        v.perf_fee_bps = 0;
        v.hwm = NAV_SCALE as u64;
        v.last_fee_ts = Clock::get()?.unix_timestamp;
        v.fee_recipient = Pubkey::default();
        v.pending_authority = Pubkey::default();

        let o = &mut ctx.accounts.oracle;
        o.vault = v.key();
        o.publisher = ctx.accounts.publisher.key();
        o.nav = NAV_SCALE as u64; // inception NAV = $1.000000
        o.ts = Clock::get()?.unix_timestamp;
        o.epoch = 0;
        o.ring = [NAV_SCALE as u64; TWAP_LEN];
        o.ring_i = 0;
        Ok(())
    }

    /// Push a fresh NAV and ADVANCE THE EPOCH. The epoch is the unit of forward-pricing: every request stamped
    /// with epoch E can only settle once the oracle has advanced past E. Publisher (ideally a multisig) must sign.
    pub fn push_nav(ctx: Context<MutateOracle>, nav: u64, ts: i64) -> Result<()> {
        let o = &mut ctx.accounts.oracle;
        require_keys_eq!(ctx.accounts.publisher.key(), o.publisher, VErr::BadPublisher);
        let now = Clock::get()?.unix_timestamp;
        require!(nav > 0, VErr::BadNav);
        require!(ts >= o.ts && ts <= now + 5, VErr::BadTs); // monotonic, not future-dated
        // on-chain sanity band: a single push may not move NAV more than 4× either way (defense vs a compromised
        // publisher key; the off-chain publisher already enforces a tighter ±25%). Blocks gross manipulation (0/10×).
        require!(nav >= o.nav / 4 && (nav as u128) <= (o.nav as u128) * 4, VErr::NavJump);
        o.nav = nav;
        o.ts = ts;
        o.epoch = o.epoch.checked_add(1).ok_or(VErr::Overflow)?;
        let ri = o.ring_i as usize;
        o.ring[ri] = nav;
        o.ring_i = (o.ring_i + 1) % TWAP_LEN as u8;
        let v = &mut ctx.accounts.vault;
        v.current_epoch = o.epoch;
        v.epoch_minted = 0; // reset per-epoch flow caps each strike
        v.epoch_redeemed = 0;
        Ok(())
    }

    /// DEPOSIT request: pull USDC into the buffer, write a receipt stamped with the CURRENT epoch.
    pub fn request_deposit(ctx: Context<RequestDeposit>, amount: u64) -> Result<()> {
        require!(!ctx.accounts.vault.paused, VErr::Paused);
        require!(amount > 0, VErr::BadAmount);
        token::transfer(
            CpiContext::new(ctx.accounts.token_program.to_account_info(), Transfer {
                from: ctx.accounts.user_usdc.to_account_info(),
                to: ctx.accounts.buffer.to_account_info(),
                authority: ctx.accounts.user.to_account_info(),
            }),
            amount,
        )?;
        let r = &mut ctx.accounts.receipt;
        r.owner = ctx.accounts.user.key();
        r.amount = amount;
        r.epoch = ctx.accounts.oracle.epoch;
        r.kind = ReceiptKind::Deposit as u8;
        Ok(())
    }

    /// SETTLE deposit: only after the oracle epoch advanced past the receipt (forward pricing). Mints shares at
    /// the MEDIAN(ring) NAV, minus fee, bounded by the per-epoch cap, requiring a FRESH NAV.
    pub fn settle_deposit(ctx: Context<SettleDeposit>) -> Result<()> {
        let v = &mut ctx.accounts.vault;
        let o = &ctx.accounts.oracle;
        let r = &ctx.accounts.receipt;
        require!(r.kind == ReceiptKind::Deposit as u8, VErr::WrongReceipt);
        require!(o.epoch > r.epoch, VErr::TooEarly); // FORWARD PRICE: a strictly later strike than the request
        require!(Clock::get()?.unix_timestamp - o.ts <= v.max_stale_secs, VErr::StaleNav);
        let nav = median(&o.ring) as u128;
        let net = (r.amount as u128) * (BPS - v.fee_bps as u64) as u128 / BPS as u128;
        let shares = u64::try_from(net * NAV_SCALE / nav).map_err(|_| VErr::Overflow)?;
        let cap = ((v.total_shares as u128) * v.cap_per_epoch_bps as u128 / BPS as u128) as u64;
        require!(v.epoch_minted.checked_add(shares).ok_or(VErr::Overflow)? <= cap.max(MIN_CAP_SHARES), VErr::EpochCap);
        v.epoch_minted += shares;
        v.total_shares = v.total_shares.checked_add(shares).ok_or(VErr::Overflow)?;
        let seeds: &[&[u8]] = &[b"vault", v.usdc_mint.as_ref(), &[v.bump]];
        token::mint_to(
            CpiContext::new_with_signer(ctx.accounts.token_program.to_account_info(), MintTo {
                mint: ctx.accounts.share_mint.to_account_info(),
                to: ctx.accounts.user_shares.to_account_info(),
                authority: v.to_account_info(),
            }, &[seeds]),
            shares,
        )?;
        Ok(())
    }

    /// REDEEM request: burn the shares now, write a receipt at the CURRENT epoch (forward-priced like deposits).
    pub fn request_redeem(ctx: Context<RequestRedeem>, shares: u64) -> Result<()> {
        require!(!ctx.accounts.vault.paused, VErr::Paused);
        require!(shares > 0, VErr::BadAmount);
        token::burn(
            CpiContext::new(ctx.accounts.token_program.to_account_info(), Burn {
                mint: ctx.accounts.share_mint.to_account_info(),
                from: ctx.accounts.user_shares.to_account_info(),
                authority: ctx.accounts.user.to_account_info(),
            }),
            shares,
        )?;
        let v = &mut ctx.accounts.vault;
        v.total_shares = v.total_shares.checked_sub(shares).ok_or(VErr::Overflow)?;
        let r = &mut ctx.accounts.receipt;
        r.owner = ctx.accounts.user.key();
        r.amount = shares;
        r.epoch = ctx.accounts.oracle.epoch;
        r.kind = ReceiptKind::Redeem as u8;
        Ok(())
    }

    /// SETTLE redeem: forward-priced + fresh; pays USDC from the buffer. If the buffer is short, pays what it can
    /// and leaves the remainder on the receipt (the keeper unwinds Pacifica → refills buffer → settles the rest).
    pub fn settle_redeem(ctx: Context<SettleRedeem>) -> Result<()> {
        let v = &mut ctx.accounts.vault;
        let o = &ctx.accounts.oracle;
        let r = &mut ctx.accounts.receipt;
        require!(r.kind == ReceiptKind::Redeem as u8, VErr::WrongReceipt);
        require!(o.epoch > r.epoch, VErr::TooEarly);
        require!(Clock::get()?.unix_timestamp - o.ts <= v.max_stale_secs, VErr::StaleNav);
        let nav = median(&o.ring) as u128;
        let gross = (r.amount as u128) * nav / NAV_SCALE;
        let owed = u64::try_from(gross * (BPS - v.fee_bps as u64) as u128 / BPS as u128).map_err(|_| VErr::Overflow)?;
        let cap = ((v.total_shares.max(r.amount) as u128) * v.cap_per_epoch_bps as u128 / BPS as u128) as u64;
        require!(v.epoch_redeemed.checked_add(r.amount).ok_or(VErr::Overflow)? <= cap.max(MIN_CAP_SHARES), VErr::EpochCap);
        let pay = owed.min(ctx.accounts.buffer.amount); // partial fill if the buffer is short
        let seeds: &[&[u8]] = &[b"vault", v.usdc_mint.as_ref(), &[v.bump]];
        if pay > 0 {
            token::transfer(
                CpiContext::new_with_signer(ctx.accounts.token_program.to_account_info(), Transfer {
                    from: ctx.accounts.buffer.to_account_info(),
                    to: ctx.accounts.user_usdc.to_account_info(),
                    authority: v.to_account_info(),
                }, &[seeds]),
                pay,
            )?;
        }
        v.epoch_redeemed += r.amount;
        // remainder stays queued: convert the unpaid (post-fee) USDC back to GROSS shares so the next settle's fee
        // application reproduces exactly the unpaid amount — i.e. the exit fee is charged ONCE, not on each partial.
        let remaining_shares = u64::try_from(((owed - pay) as u128) * NAV_SCALE * BPS as u128 / (nav * (BPS - v.fee_bps as u64) as u128)).unwrap_or(0);
        r.amount = remaining_shares;
        if remaining_shares == 0 { r.kind = ReceiptKind::Closed as u8; }
        Ok(())
    }

    // ---- AUTHORITY (custody trust-point — multisig in production) ----

    /// Sweep idle buffer USDC to the Pacifica strategy wallet (which deposits it to Pacifica off-chain). Keep a
    /// configurable share in the buffer for redemptions; never sweep below it.
    pub fn sweep_to_strategy(ctx: Context<AuthorityXfer>, amount: u64) -> Result<()> {
        let v = &ctx.accounts.vault;
        // governance authority (multisig) OR the operational keeper (the strategy wallet) may sweep. The dest below is
        // hard-locked to the strategy wallet's ATA, so the keeper can only push buffer→strategy, never divert funds.
        require!(ctx.accounts.authority.key() == v.authority || ctx.accounts.authority.key() == v.strategy_wallet, VErr::BadAuthority);
        require_keys_eq!(ctx.accounts.dest.key(), get_ata(&v.strategy_wallet, &v.usdc_mint), VErr::BadDest);
        let seeds: &[&[u8]] = &[b"vault", v.usdc_mint.as_ref(), &[v.bump]];
        token::transfer(
            CpiContext::new_with_signer(ctx.accounts.token_program.to_account_info(), Transfer {
                from: ctx.accounts.buffer.to_account_info(),
                to: ctx.accounts.dest.to_account_info(),
                authority: v.to_account_info(),
            }, &[seeds]),
            amount,
        )?;
        Ok(())
    }

    pub fn set_params(ctx: Context<AdminOnly>, fee_bps: u16, max_stale_secs: i64, cap_per_epoch_bps: u16) -> Result<()> {
        require!(fee_bps <= 500 && cap_per_epoch_bps <= 10_000 && max_stale_secs > 0, VErr::BadParams);
        let v = &mut ctx.accounts.vault;
        require_keys_eq!(ctx.accounts.authority.key(), v.authority, VErr::BadAuthority);
        v.fee_bps = fee_bps; v.max_stale_secs = max_stale_secs; v.cap_per_epoch_bps = cap_per_epoch_bps;
        Ok(())
    }

    pub fn set_paused(ctx: Context<AdminOnly>, paused: bool) -> Result<()> {
        let v = &mut ctx.accounts.vault;
        require_keys_eq!(ctx.accounts.authority.key(), v.authority, VErr::BadAuthority);
        v.paused = paused;
        Ok(())
    }

    // ---- GOVERNANCE: 2-step authority handoff (to a multisig) + publisher rotation ----

    /// Step 1: current authority nominates a new authority (e.g. a Squads multisig). Does NOT take effect yet.
    pub fn transfer_authority(ctx: Context<AdminOnly>, new_authority: Pubkey) -> Result<()> {
        let v = &mut ctx.accounts.vault;
        require_keys_eq!(ctx.accounts.authority.key(), v.authority, VErr::BadAuthority);
        v.pending_authority = new_authority;
        Ok(())
    }

    /// Step 2: the nominee accepts, becoming authority. 2-step prevents handing control to a wrong/un-spendable key.
    pub fn accept_authority(ctx: Context<AcceptAuthority>) -> Result<()> {
        let v = &mut ctx.accounts.vault;
        require!(v.pending_authority != Pubkey::default(), VErr::NoPending);
        require_keys_eq!(ctx.accounts.new_authority.key(), v.pending_authority, VErr::BadAuthority);
        v.authority = v.pending_authority;
        v.pending_authority = Pubkey::default();
        Ok(())
    }

    /// Rotate the NAV publisher (to a multisig publisher). Authority-only.
    pub fn set_publisher(ctx: Context<SetPublisher>, new_publisher: Pubkey) -> Result<()> {
        let v = &ctx.accounts.vault;
        require_keys_eq!(ctx.accounts.authority.key(), v.authority, VErr::BadAuthority);
        ctx.accounts.oracle.publisher = new_publisher;
        Ok(())
    }

    // ---- OPERATOR FEES (your revenue) ----

    /// Configure the operator fee schedule. `fee_recipient` is the operator's vDBX (share) token account that
    /// fee-shares are minted into; the operator later redeems them for USDC like any holder. Authority-only.
    pub fn set_fee_config(ctx: Context<SetFeeConfig>, mgmt_fee_bps: u16, perf_fee_bps: u16) -> Result<()> {
        require!(mgmt_fee_bps <= 1_000 && perf_fee_bps <= 5_000, VErr::BadParams); // ≤10%/yr mgmt, ≤50% performance
        let v = &mut ctx.accounts.vault;
        require_keys_eq!(ctx.accounts.authority.key(), v.authority, VErr::BadAuthority);
        v.mgmt_fee_bps = mgmt_fee_bps;
        v.perf_fee_bps = perf_fee_bps;
        v.fee_recipient = ctx.accounts.fee_recipient.key();
        Ok(())
    }

    /// Accrue management (time-proportional on AUM) + performance (on NAV gains above the high-water mark) fees,
    /// minting the equivalent vDBX shares to the operator's fee_recipient. Permissionless (keeper-callable): the
    /// proceeds can ONLY go to the pre-set fee_recipient, and dilution is bounded by the configured rates.
    pub fn accrue_fees(ctx: Context<AccrueFees>) -> Result<()> {
        let v = &mut ctx.accounts.vault;
        let o = &ctx.accounts.oracle;
        require!(v.fee_recipient != Pubkey::default(), VErr::NoFeeRecipient);
        require_keys_eq!(ctx.accounts.fee_share_account.key(), v.fee_recipient, VErr::BadDest);
        let now = Clock::get()?.unix_timestamp;
        require!(now - o.ts <= v.max_stale_secs, VErr::StaleNav);
        let nav = median(&o.ring) as u128; // median NAV — resists a single spiked tick inflating the perf fee / HWM
        let total = v.total_shares as u128;
        if total == 0 { v.last_fee_ts = now; return Ok(()); }
        let aum = total * nav / NAV_SCALE; // USDC (6dp)
        // management fee: AUM × rate × elapsed / year
        let dt = (now - v.last_fee_ts).max(0) as u128;
        let mgmt = aum * v.mgmt_fee_bps as u128 * dt / (BPS as u128 * SECONDS_PER_YEAR as u128);
        // performance fee: rate × gain above the high-water mark, then raise the HWM
        let mut perf = 0u128;
        if nav > v.hwm as u128 {
            let gain = (nav - v.hwm as u128) * total / NAV_SCALE;
            perf = gain * v.perf_fee_bps as u128 / BPS as u128;
            v.hwm = nav as u64;
        }
        v.last_fee_ts = now;
        let fee_value = mgmt + perf;
        if fee_value == 0 || fee_value >= aum { return Ok(()); }
        // dilution-preserving: operator ends owning fee_value/aum of the fund
        let fee_shares = u64::try_from(total * fee_value / (aum - fee_value)).map_err(|_| VErr::Overflow)?;
        if fee_shares == 0 { return Ok(()); }
        v.total_shares = v.total_shares.checked_add(fee_shares).ok_or(VErr::Overflow)?;
        let seeds: &[&[u8]] = &[b"vault", v.usdc_mint.as_ref(), &[v.bump]];
        token::mint_to(
            CpiContext::new_with_signer(ctx.accounts.token_program.to_account_info(), MintTo {
                mint: ctx.accounts.share_mint.to_account_info(),
                to: ctx.accounts.fee_share_account.to_account_info(),
                authority: v.to_account_info(),
            }, &[seeds]),
            fee_shares,
        )?;
        Ok(())
    }

    /// Create the on-chain Metaplex token metadata (name/symbol/uri) for the vDBX share mint. The mint authority is
    /// the vault PDA, so only the program can do this. Authority-gated; update authority = the vault authority (multisig).
    pub fn create_metadata(ctx: Context<CreateMetadata>, name: String, symbol: String, uri: String) -> Result<()> {
        let v = &ctx.accounts.vault;
        require_keys_eq!(ctx.accounts.authority.key(), v.authority, VErr::BadAuthority);
        let seeds: &[&[u8]] = &[b"vault", v.usdc_mint.as_ref(), &[v.bump]];
        create_metadata_accounts_v3(
            CpiContext::new_with_signer(ctx.accounts.token_metadata_program.to_account_info(), CreateMetadataAccountsV3 {
                metadata: ctx.accounts.metadata.to_account_info(),
                mint: ctx.accounts.share_mint.to_account_info(),
                mint_authority: v.to_account_info(),
                payer: ctx.accounts.authority.to_account_info(),
                update_authority: ctx.accounts.authority.to_account_info(),
                system_program: ctx.accounts.system_program.to_account_info(),
                rent: ctx.accounts.rent.to_account_info(),
            }, &[seeds]),
            DataV2 { name, symbol, uri, seller_fee_basis_points: 0, creators: None, collection: None, uses: None },
            true,  // is_mutable
            true,  // update_authority_is_signer (the multisig signs)
            None,
        )?;
        Ok(())
    }
}

// ---- helpers ----
fn median(ring: &[u64; TWAP_LEN]) -> u64 { let mut a = *ring; a.sort_unstable(); a[TWAP_LEN / 2] }
fn get_ata(owner: &Pubkey, mint: &Pubkey) -> Pubkey { anchor_spl::associated_token::get_associated_token_address(owner, mint) }

// ---- state ----
#[account]
#[derive(InitSpace)]
pub struct Vault {
    pub authority: Pubkey, pub usdc_mint: Pubkey, pub share_mint: Pubkey, pub buffer: Pubkey, pub strategy_wallet: Pubkey,
    pub total_shares: u64, pub fee_bps: u16, pub max_stale_secs: i64, pub cap_per_epoch_bps: u16,
    pub current_epoch: u64, pub epoch_minted: u64, pub epoch_redeemed: u64, pub paused: bool, pub bump: u8,
    // operator fees
    pub mgmt_fee_bps: u16, pub perf_fee_bps: u16, pub hwm: u64, pub last_fee_ts: i64, pub fee_recipient: Pubkey,
    // governance: 2-step authority handoff to a multisig
    pub pending_authority: Pubkey,
}
#[account]
#[derive(InitSpace)]
pub struct NavOracle { pub vault: Pubkey, pub publisher: Pubkey, pub nav: u64, pub ts: i64, pub epoch: u64, pub ring: [u64; TWAP_LEN], pub ring_i: u8 }
#[account]
#[derive(InitSpace)]
pub struct Receipt { pub owner: Pubkey, pub amount: u64, pub epoch: u64, pub kind: u8 }
#[repr(u8)] pub enum ReceiptKind { Deposit = 0, Redeem = 1, Closed = 2 }

// ---- contexts (sizes/PDAs abbreviated for the scaffold) ----
#[derive(Accounts)]
pub struct Initialize<'info> {
    #[account(init, payer = authority, space = 8 + Vault::INIT_SPACE, seeds = [b"vault", usdc_mint.key().as_ref()], bump)]
    pub vault: Account<'info, Vault>,
    #[account(init, payer = authority, space = 8 + NavOracle::INIT_SPACE)]
    pub oracle: Account<'info, NavOracle>,
    pub usdc_mint: Account<'info, Mint>,
    #[account(constraint = share_mint.mint_authority == anchor_lang::solana_program::program_option::COption::Some(vault.key()) @ VErr::BadMintAuthority)]
    pub share_mint: Account<'info, Mint>,
    #[account(token::mint = usdc_mint, token::authority = vault)] pub buffer: Account<'info, TokenAccount>,
    /// CHECK: owner of the off-chain Pacifica deposit wallet
    pub strategy_wallet: UncheckedAccount<'info>,
    /// CHECK: the NAV publisher key (multisig)
    pub publisher: UncheckedAccount<'info>,
    #[account(mut)] pub authority: Signer<'info>,
    pub system_program: Program<'info, System>, pub token_program: Program<'info, Token>,
}
#[derive(Accounts)]
pub struct MutateOracle<'info> {
    #[account(mut, seeds = [b"vault", vault.usdc_mint.as_ref()], bump = vault.bump)] pub vault: Account<'info, Vault>,
    #[account(mut, has_one = vault)] pub oracle: Account<'info, NavOracle>,
    pub publisher: Signer<'info>,
}
#[derive(Accounts)]
pub struct RequestDeposit<'info> {
    #[account(seeds = [b"vault", vault.usdc_mint.as_ref()], bump = vault.bump)] pub vault: Account<'info, Vault>,
    #[account(has_one = vault)] pub oracle: Account<'info, NavOracle>,
    #[account(init, payer = user, space = 8 + Receipt::INIT_SPACE)] pub receipt: Account<'info, Receipt>,
    #[account(mut, address = vault.buffer)] pub buffer: Account<'info, TokenAccount>,
    #[account(mut)] pub user_usdc: Account<'info, TokenAccount>,
    #[account(mut)] pub user: Signer<'info>,
    pub system_program: Program<'info, System>, pub token_program: Program<'info, Token>,
}
#[derive(Accounts)]
pub struct SettleDeposit<'info> {
    #[account(mut, seeds = [b"vault", vault.usdc_mint.as_ref()], bump = vault.bump)] pub vault: Account<'info, Vault>,
    #[account(has_one = vault)] pub oracle: Account<'info, NavOracle>,
    #[account(mut, close = owner, constraint = receipt.owner == owner.key())] pub receipt: Account<'info, Receipt>,
    #[account(mut, address = vault.share_mint)] pub share_mint: Account<'info, Mint>,
    #[account(mut, constraint = user_shares.owner == receipt.owner @ VErr::BadDest, constraint = user_shares.mint == vault.share_mint @ VErr::BadDest)] pub user_shares: Account<'info, TokenAccount>,
    /// CHECK: receipt owner, paid the rent refund
    #[account(mut)] pub owner: UncheckedAccount<'info>,
    pub token_program: Program<'info, Token>,
}
#[derive(Accounts)]
pub struct RequestRedeem<'info> {
    #[account(mut, seeds = [b"vault", vault.usdc_mint.as_ref()], bump = vault.bump)] pub vault: Account<'info, Vault>,
    #[account(has_one = vault)] pub oracle: Account<'info, NavOracle>,
    #[account(init, payer = user, space = 8 + Receipt::INIT_SPACE)] pub receipt: Account<'info, Receipt>,
    #[account(mut, address = vault.share_mint)] pub share_mint: Account<'info, Mint>,
    #[account(mut)] pub user_shares: Account<'info, TokenAccount>,
    #[account(mut)] pub user: Signer<'info>,
    pub system_program: Program<'info, System>, pub token_program: Program<'info, Token>,
}
#[derive(Accounts)]
pub struct SettleRedeem<'info> {
    #[account(mut, seeds = [b"vault", vault.usdc_mint.as_ref()], bump = vault.bump)] pub vault: Account<'info, Vault>,
    #[account(has_one = vault)] pub oracle: Account<'info, NavOracle>,
    #[account(mut, constraint = receipt.owner == owner.key())] pub receipt: Account<'info, Receipt>,
    #[account(mut, address = vault.buffer)] pub buffer: Account<'info, TokenAccount>,
    #[account(mut, constraint = user_usdc.owner == receipt.owner @ VErr::BadDest, constraint = user_usdc.mint == vault.usdc_mint @ VErr::BadDest)] pub user_usdc: Account<'info, TokenAccount>,
    /// CHECK: receipt owner
    pub owner: UncheckedAccount<'info>,
    pub token_program: Program<'info, Token>,
}
#[derive(Accounts)]
pub struct AuthorityXfer<'info> {
    #[account(seeds = [b"vault", vault.usdc_mint.as_ref()], bump = vault.bump)] pub vault: Account<'info, Vault>,
    #[account(mut, address = vault.buffer)] pub buffer: Account<'info, TokenAccount>,
    #[account(mut)] pub dest: Account<'info, TokenAccount>,
    pub authority: Signer<'info>, pub token_program: Program<'info, Token>,
}
#[derive(Accounts)]
pub struct AdminOnly<'info> {
    #[account(mut, seeds = [b"vault", vault.usdc_mint.as_ref()], bump = vault.bump)] pub vault: Account<'info, Vault>,
    pub authority: Signer<'info>,
}
#[derive(Accounts)]
pub struct SetFeeConfig<'info> {
    #[account(mut, seeds = [b"vault", vault.usdc_mint.as_ref()], bump = vault.bump)] pub vault: Account<'info, Vault>,
    #[account(token::mint = vault.share_mint)] pub fee_recipient: Account<'info, TokenAccount>,
    pub authority: Signer<'info>,
}
#[derive(Accounts)]
pub struct AcceptAuthority<'info> {
    #[account(mut, seeds = [b"vault", vault.usdc_mint.as_ref()], bump = vault.bump)] pub vault: Account<'info, Vault>,
    pub new_authority: Signer<'info>,
}
#[derive(Accounts)]
pub struct SetPublisher<'info> {
    #[account(seeds = [b"vault", vault.usdc_mint.as_ref()], bump = vault.bump)] pub vault: Account<'info, Vault>,
    #[account(mut, has_one = vault)] pub oracle: Account<'info, NavOracle>,
    pub authority: Signer<'info>,
}
#[derive(Accounts)]
pub struct AccrueFees<'info> {
    #[account(mut, seeds = [b"vault", vault.usdc_mint.as_ref()], bump = vault.bump)] pub vault: Account<'info, Vault>,
    #[account(has_one = vault)] pub oracle: Account<'info, NavOracle>,
    #[account(mut, address = vault.share_mint)] pub share_mint: Account<'info, Mint>,
    #[account(mut)] pub fee_share_account: Account<'info, TokenAccount>,
    pub token_program: Program<'info, Token>,
}

#[derive(Accounts)]
pub struct CreateMetadata<'info> {
    #[account(seeds = [b"vault", vault.usdc_mint.as_ref()], bump = vault.bump)] pub vault: Account<'info, Vault>,
    /// CHECK: Metaplex metadata PDA — validated by the token-metadata program
    #[account(mut)] pub metadata: UncheckedAccount<'info>,
    #[account(address = vault.share_mint)] pub share_mint: Account<'info, Mint>,
    #[account(mut)] pub authority: Signer<'info>,
    pub token_metadata_program: Program<'info, Metadata>,
    pub system_program: Program<'info, System>,
    pub rent: Sysvar<'info, Rent>,
}

#[error_code]
pub enum VErr {
    #[msg("bad params")] BadParams, #[msg("paused")] Paused, #[msg("bad amount")] BadAmount, #[msg("bad nav")] BadNav,
    #[msg("bad ts")] BadTs, #[msg("bad publisher")] BadPublisher, #[msg("bad authority")] BadAuthority,
    #[msg("too early - forward pricing requires a later epoch")] TooEarly, #[msg("stale nav")] StaleNav,
    #[msg("per-epoch cap exceeded")] EpochCap, #[msg("wrong receipt kind")] WrongReceipt, #[msg("bad dest ata")] BadDest,
    #[msg("share mint authority must be the vault PDA")] BadMintAuthority, #[msg("overflow")] Overflow,
    #[msg("fee recipient not configured")] NoFeeRecipient,
    #[msg("no pending authority")] NoPending,
    #[msg("nav moved too far in one push")] NavJump,
}
