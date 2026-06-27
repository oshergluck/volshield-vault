# VolShield Directional Basket Vault (`dbx_vault`)

On-chain Anchor program powering the VolShield **vDBX** fund-share vault on Solana mainnet.
Users mint **vDBX** by depositing USDC and redeem it back to USDC, both at the fund's
on-chain **NAV** — fully **non-custodial** and **forward-priced**.

| | |
|---|---|
| Program ID | `HLR2shTDi5YDxMgzZXbMdP3mDEhFgarD39QpjUWnfstJ` |
| Network | Solana `mainnet-beta` |
| vDBX mint | `8XFzqpyeU216f1c15JWGPm39XdYHUuUuh7xkpUJkgpDU` |
| Vault PDA (program-owned) | `J6ypVCUUT7ArXooXH6ApRrDx5b921RrrWzS1udEBLgUo` |
| Governance | Squads multisig `56wfKcam46u6ZSB12Ke5gm1WRmbzCtrDm7MEfqnHP14M` (2-of-2) |
| dApp | https://app.volshield.io |
| Toolchain | Anchor 0.31.1 · Solana 4.0.2 |

## What it does
- `request_deposit` / `settle_deposit` — user deposits USDC; vDBX is minted at NAV after the next settlement epoch.
- `request_redeem` / `settle_redeem` — user burns vDBX; receives USDC at NAV.
- `push_nav` — NAV oracle (median of a TWAP ring; freshness-gated).
- Buffer management, operator fees (mgmt + perf-above-HWM), 2-step authority handoff to a multisig.

All user transactions move **only the user's own funds, by their own signature** — no unlimited approvals, no authority changes, funds only ever go to the program-owned vault PDA.

## Verify the on-chain build
```bash
cargo install solana-verify
solana-verify verify-from-repo --remote \
  https://github.com/<your-org>/volshield-vault \
  --program-id HLR2shTDi5YDxMgzZXbMdP3mDEhFgarD39QpjUWnfstJ \
  --library-name dbx_vault
```
