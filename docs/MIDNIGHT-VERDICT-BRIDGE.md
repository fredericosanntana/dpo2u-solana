# Midnight Verdict Bridge

`solana-programs/programs/midnight-verdict-bridge` brings sealed Midnight
TravelRuleGate verdicts to Solana. The proof stays on Midnight, which provides
selective disclosure. Solana receives the verdict and its anchors, so that
Solana programs, wallets and AI agents that pay per call over x402 can read the
result or gate on it.

Program ID (devnet, provisional): `8yTsEFFpRwq2L8mBoGEdbBaw5wxxhjwaxzZSQXDDWDDc`

## Flow

```
Midnight (preview / mainnet)                Solana (devnet → mainnet)
───────────────────────────                 ─────────────────────────────────
TravelRuleGate v12+                          midnight-verdict-bridge
  evaluateTransfer (in-circuit sanctions       record_verdict  ← relayer quorum
  non-membership + Travel Rule policy)           │
  → sealed verdict, tx hash, block               ▼
          │                                    VerdictRecord PDA
          ▼                                    ["verdict", source_contract, transfer_id]
dpo2u-midnight scripts/export-verdict.ts         │
  canonical dpo2u.travel-rule-verdict/1          ├─ read by agents / Gecko / explorers
  + sha256 digest                                └─ assert_pass  ← CPI from escrow, DvP, vaults
          │
          ▼
relayer (dpo2u-midnight scripts/lib/solana-verdict.ts, PR #42) ─────────┘
```

## Trust model

Solana cannot verify Midnight proofs natively: Midnight uses a BLS12-381 proof
system, and Solana only offers the `alt_bn128` precompile. In v0.1, a verdict is
written only when an **M-of-N quorum of registered relayers co-signs the same
transaction**. Before signing, each relayer re-reads the sealed verdict from the
Midnight indexer. Anyone can repeat that check, because the record keeps
`midnight_tx_hash`, `midnight_block` and the `digest` of the canonical verdict.

Roadmap: replace the quorum with a succinct proof (SP1 Groth16 over BN254) of
the Midnight verdict, verified by the existing `dpo2u-compliance-verifier`.

## Data protection (LGPD / GDPR)

- **Minimisation (LGPD art. 6 III, GDPR art. 5(1)(c)).** No personal data and
  no per-party identifiers go on-chain, hashed or not. Originator and
  beneficiary commitments stay in the off-chain canonical verdict and are bound
  only through `digest`. A public chain is permanent, so the right to erasure
  (LGPD art. 18 VI, GDPR art. 17) can only be honoured by never writing them.
- **Gate floor.** Only `code_version >= 12` is accepted (v12 = keyed screening
  pepper). Older gates are refused.
- **What is stored:** verdict, reason code, rule-pack `policy_hash`, public
  sanctions-list root and validity, Midnight anchors, digest, and an optional
  opaque `payment_ref` (sha256 of the x402 payment signature).
- **Travel Rule:** the full originator/beneficiary payload is exchanged
  off-chain between VASPs, under the DPO disclosure flow already in
  dpo2u-midnight.

## Instructions

| Instruction | Who | What |
|---|---|---|
| `initialize(relayers, threshold, max_verdict_age_secs)` | deployer (becomes admin) | singleton config `["config"]` |
| `set_relayers(relayers, threshold)` | admin | rotate quorum (1..=7 relayers) |
| `set_max_verdict_age(secs)` | admin | default freshness window for `assert_pass` |
| `set_paused(bool)` | admin | stop writes and gating |
| `transfer_admin()` | admin + new admin co-sign | hand over to a Squads v4 vault |
| `record_verdict(VerdictArgs)` | relayer quorum | writes `VerdictRecord` |
| `revoke_verdict(reason)` | admin | reorg, relayer error, superseded snapshot (PDA kept) |
| `assert_pass(expected_network?, expected_policy_hash?, max_age_secs?)` | anyone / CPI | Ok only if PASS, not revoked, sanctions snapshot valid, fresh, right Midnight network and rule pack. Mainnet consumers must pass `expected_network = 2` |

### `record_verdict` wire format

Anchor discriminator `sha256("global:record_verdict")[0..8]`, then Borsh, 254
bytes in total:

| # | field | type |
|---|---|---|
| 1 | network | u8 (0 preview, 1 preprod, 2 mainnet) |
| 2 | code_version | u16 (>= 12) |
| 3 | source_contract | [u8; 32] (Midnight gate address) |
| 4 | transfer_id | [u8; 32] |
| 5 | verdict | u8 (1 PASS, 2 FAIL) |
| 6 | released | bool (only with PASS) |
| 7 | reason | u8 |
| 8 | policy_hash | [u8; 32] |
| 9 | sanctions_list_root | [u8; 32] |
| 10 | sanctions_valid_until | i64 |
| 11 | midnight_tx_hash | [u8; 32] (non-zero; the Midnight tx id without its leading `00` tag byte — prefix `00` when looking it up in the Midnight indexer) |
| 12 | midnight_block | u64 |
| 13 | digest | [u8; 32] (non-zero) |
| 14 | payment_ref | [u8; 32] (sha256 of the x402 settlement tx signature as its base58 UTF-8 string; zeros if none) |

Accounts: `payer` (signer, writable; counts toward the quorum if registered),
`config` (writable), `verdict` PDA (writable), system program, then any extra
relayers as signer remaining accounts.

## x402 on Solana: how a paid call maps to the chain

1. An agent (for example Gecko, routing a counterparty question) calls
   `POST /api/v1/agent/check` and receives `402` with two `accepts` entries:
   Stellar USDC and Solana USDC.
2. The agent pays in USDC on Solana. The gateway returns the verdict JSON (with
   source and date) and the `VerdictRecord` address.
3. `payment_ref = sha256(utf8(base58 settlement signature))` links the paid call to the
   on-chain record without exposing the payer.

## Deploy (devnet)

```bash
cd solana-programs
anchor build -p midnight-verdict-bridge
solana program deploy target/deploy/midnight_verdict_bridge.so \
  --program-id <program keypair> --url devnet
# then, in the same session, initialize with the relayer pubkey (1-of-1 on devnet):
#   initialize([RELAYER_PUBKEY], 1, 86400)
```

If the program keypair is regenerated, run `anchor keys sync` and update the ID
in `Anchor.toml`, `tests/helpers.ts`, this file and the dpo2u-midnight relayer.

Known v0.1 limit: `initialize` is first-come. Run it right after deploy, and
check `config.admin` before announcing the address. Mainnet deploy waits for
Frederico's OK, with admin moved to the Squads vault.
