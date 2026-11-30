// anchor-lang 0.31.1 #[program] macro expands to deprecated AccountInfo::realloc
// and emits unknown cfg conditions; bump to 0.32+ pending workspace migration.
#![allow(deprecated, unexpected_cfgs)]

//! DPO2U Midnight Verdict Bridge — Midnight TravelRuleGate verdicts on Solana.
//!
//! The proof stays on Midnight. TravelRuleGate (Compact, v12+) screens a
//! transfer in-circuit (Travel Rule policy + sanctions non-membership over an
//! indexed Merkle tree) and seals a verdict on the Midnight ledger. This
//! program carries that sealed verdict to Solana so that Solana programs,
//! wallets and AI agents (x402 buyers) can read it or gate on it via CPI.
//!
//! Trust model (v0.1, stated plainly):
//!   - Solana cannot verify Midnight proofs natively (Midnight uses a
//!     BLS12-381 proof system; Solana only has the alt_bn128 precompile).
//!   - So a verdict is written only when an M-of-N quorum of registered
//!     relayers co-signs the same transaction. Each relayer is expected to
//!     re-read the sealed verdict from the Midnight indexer (tx hash + block)
//!     before signing. Anyone can do the same check off-chain, because the
//!     record keeps the Midnight anchors (`midnight_tx_hash`, `midnight_block`)
//!     and the sha256 `digest` of the canonical verdict
//!     (`dpo2u.travel-rule-verdict/1`).
//!   - Roadmap: replace the quorum with a succinct proof of the Midnight
//!     verdict (SP1 Groth16 over BN254, verifiable with the existing
//!     dpo2u-compliance-verifier).
//!
//! Data protection (LGPD art. 6 III / GDPR art. 5(1)(c), minimisation):
//!   - No personal data and no per-party identifiers go on-chain. Originator
//!     and beneficiary commitments stay in the off-chain canonical verdict and
//!     are bound only through `digest`. A public chain is permanent and
//!     unerasable, so even hashed identifiers are kept off it.
//!   - Only gates with `code_version >= 12` are accepted (v12 = keyed
//!     screening pepper; earlier gates are refused).
//!   - What is stored: verdict, reason code, rule-pack `policy_hash`, public
//!     sanctions-list root and validity, Midnight anchors, digest, and an
//!     optional opaque `payment_ref` (hash of the x402 payment).

use anchor_lang::prelude::*;

declare_id!("8yTsEFFpRwq2L8mBoGEdbBaw5wxxhjwaxzZSQXDDWDDc");

/// Maximum relayers in the quorum set.
pub const MAX_RELAYERS: usize = 7;
/// Oldest TravelRuleGate code version accepted (v12 = LGPD keyed screening).
pub const MIN_CODE_VERSION: u16 = 12;

pub const VERDICT_PASS: u8 = 1;
pub const VERDICT_FAIL: u8 = 2;

pub const NETWORK_PREVIEW: u8 = 0;
pub const NETWORK_PREPROD: u8 = 1;
pub const NETWORK_MAINNET: u8 = 2;

#[program]
pub mod midnight_verdict_bridge {
    use super::*;

    /// One-time setup. The signer becomes admin.
    ///
    /// NOTE: run in the same deploy step as `solana program deploy` (see
    /// docs/MIDNIGHT-VERDICT-BRIDGE.md); the config PDA is a singleton, so a
    /// second call fails.
    pub fn initialize(
        ctx: Context<Initialize>,
        relayers: Vec<Pubkey>,
        threshold: u8,
        max_verdict_age_secs: i64,
    ) -> Result<()> {
        validate_relayers(&relayers, threshold)?;
        require!(max_verdict_age_secs > 0, BridgeErr::InvalidMaxAge);

        let cfg = &mut ctx.accounts.config;
        cfg.admin = ctx.accounts.admin.key();
        cfg.relayers = relayers.clone();
        cfg.threshold = threshold;
        cfg.max_verdict_age_secs = max_verdict_age_secs;
        cfg.paused = false;
        cfg.verdict_count = 0;
        cfg.bump = ctx.bumps.config;

        emit!(RelayersUpdated {
            admin: cfg.admin,
            relayers,
            threshold
        });
        Ok(())
    }

    /// Replace the relayer set and quorum threshold (admin only).
    pub fn set_relayers(
        ctx: Context<AdminOnly>,
        relayers: Vec<Pubkey>,
        threshold: u8,
    ) -> Result<()> {
        validate_relayers(&relayers, threshold)?;
        let cfg = &mut ctx.accounts.config;
        cfg.relayers = relayers.clone();
        cfg.threshold = threshold;
        emit!(RelayersUpdated {
            admin: cfg.admin,
            relayers,
            threshold
        });
        Ok(())
    }

    /// Change the default freshness window used by `assert_pass`.
    pub fn set_max_verdict_age(ctx: Context<AdminOnly>, max_verdict_age_secs: i64) -> Result<()> {
        require!(max_verdict_age_secs > 0, BridgeErr::InvalidMaxAge);
        ctx.accounts.config.max_verdict_age_secs = max_verdict_age_secs;
        Ok(())
    }

    /// Pause / resume writes and `assert_pass` (admin only).
    pub fn set_paused(ctx: Context<AdminOnly>, paused: bool) -> Result<()> {
        ctx.accounts.config.paused = paused;
        emit!(PausedSet { paused });
        Ok(())
    }

    /// Hand admin to a new key. Both keys must sign, so admin cannot be sent
    /// to a mistyped address. Intended target: a Squads v4 multisig vault.
    pub fn transfer_admin(ctx: Context<TransferAdmin>) -> Result<()> {
        ctx.accounts.config.admin = ctx.accounts.new_admin.key();
        Ok(())
    }

    /// Record a sealed Midnight verdict.
    ///
    /// Relayers that co-sign are passed as `remaining_accounts` (signers).
    /// The fee payer counts too when it is a relayer. Distinct registered
    /// relayer signatures must reach `config.threshold`.
    pub fn record_verdict<'info>(
        ctx: Context<'_, '_, 'info, 'info, RecordVerdict<'info>>,
        args: VerdictArgs,
    ) -> Result<()> {
        let cfg = &ctx.accounts.config;
        require!(!cfg.paused, BridgeErr::Paused);

        // --- quorum ---
        let mut signers: Vec<Pubkey> = Vec::with_capacity(MAX_RELAYERS);
        let payer = ctx.accounts.payer.key();
        if cfg.relayers.contains(&payer) {
            signers.push(payer);
        }
        for acc in ctx.remaining_accounts.iter() {
            require!(acc.is_signer, BridgeErr::RelayerNotSigner);
            require!(cfg.relayers.contains(acc.key), BridgeErr::UnknownRelayer);
            if !signers.contains(acc.key) {
                signers.push(*acc.key);
            }
        }
        require!(
            signers.len() >= cfg.threshold as usize,
            BridgeErr::QuorumNotReached
        );

        // --- verdict sanity ---
        require!(
            args.network <= NETWORK_MAINNET,
            BridgeErr::InvalidNetwork
        );
        require!(
            args.code_version >= MIN_CODE_VERSION,
            BridgeErr::GateTooOld
        );
        require!(
            args.verdict == VERDICT_PASS || args.verdict == VERDICT_FAIL,
            BridgeErr::InvalidVerdict
        );
        if args.released {
            require!(args.verdict == VERDICT_PASS, BridgeErr::ReleasedWithoutPass);
        }
        require!(args.digest != [0u8; 32], BridgeErr::EmptyDigest);
        require!(
            args.midnight_tx_hash != [0u8; 32],
            BridgeErr::EmptyMidnightAnchor
        );

        let now = Clock::get()?.unix_timestamp;
        let rec = &mut ctx.accounts.verdict;
        rec.network = args.network;
        rec.code_version = args.code_version;
        rec.source_contract = args.source_contract;
        rec.transfer_id = args.transfer_id;
        rec.verdict = args.verdict;
        rec.released = args.released;
        rec.reason = args.reason;
        rec.policy_hash = args.policy_hash;
        rec.sanctions_list_root = args.sanctions_list_root;
        rec.sanctions_valid_until = args.sanctions_valid_until;
        rec.midnight_tx_hash = args.midnight_tx_hash;
        rec.midnight_block = args.midnight_block;
        rec.digest = args.digest;
        rec.payment_ref = args.payment_ref;
        rec.recorded_at = now;
        rec.recorded_by = payer;
        rec.quorum = signers.len() as u8;
        rec.revoked_at = None;
        rec.revoke_reason = 0;
        rec.bump = ctx.bumps.verdict;

        let cfg = &mut ctx.accounts.config;
        cfg.verdict_count = cfg.verdict_count.saturating_add(1);

        emit!(VerdictRecorded {
            source_contract: rec.source_contract,
            transfer_id: rec.transfer_id,
            verdict: rec.verdict,
            reason: rec.reason,
            policy_hash: rec.policy_hash,
            digest: rec.digest,
            midnight_tx_hash: rec.midnight_tx_hash,
            quorum: rec.quorum,
            recorded_at: now,
        });
        Ok(())
    }

    /// Revoke a recorded verdict (admin only): Midnight reorg, relayer error,
    /// superseded sanctions snapshot. The PDA stays as an audit trail.
    pub fn revoke_verdict(ctx: Context<RevokeVerdict>, reason: u8) -> Result<()> {
        let rec = &mut ctx.accounts.verdict;
        require!(rec.revoked_at.is_none(), BridgeErr::AlreadyRevoked);
        let now = Clock::get()?.unix_timestamp;
        rec.revoked_at = Some(now);
        rec.revoke_reason = reason;
        emit!(VerdictRevoked {
            source_contract: rec.source_contract,
            transfer_id: rec.transfer_id,
            reason,
            revoked_at: now,
        });
        Ok(())
    }

    /// CPI gate: succeeds only if the verdict is PASS, not revoked, the
    /// sanctions snapshot is still valid, it is fresh enough, and (optionally)
    /// it came from the expected Midnight network and rule pack. Other
    /// programs call this before releasing funds; off-chain callers can
    /// simulate it. A mainnet consumer should always pass
    /// `expected_network = Some(NETWORK_MAINNET)` so preview/preprod verdicts
    /// are rejected.
    pub fn assert_pass(
        ctx: Context<AssertPass>,
        expected_network: Option<u8>,
        expected_policy_hash: Option<[u8; 32]>,
        max_age_secs: Option<i64>,
    ) -> Result<()> {
        let cfg = &ctx.accounts.config;
        let rec = &ctx.accounts.verdict;
        require!(!cfg.paused, BridgeErr::Paused);
        require!(rec.revoked_at.is_none(), BridgeErr::VerdictRevoked);
        require!(rec.verdict == VERDICT_PASS, BridgeErr::VerdictNotPass);

        let now = Clock::get()?.unix_timestamp;
        require!(
            now <= rec.sanctions_valid_until,
            BridgeErr::SanctionsSnapshotExpired
        );
        let max_age = max_age_secs.unwrap_or(cfg.max_verdict_age_secs);
        require!(max_age > 0, BridgeErr::InvalidMaxAge);
        require!(
            now.saturating_sub(rec.recorded_at) <= max_age,
            BridgeErr::VerdictTooOld
        );
        if let Some(n) = expected_network {
            require!(n == rec.network, BridgeErr::NetworkMismatch);
        }
        if let Some(p) = expected_policy_hash {
            require!(p == rec.policy_hash, BridgeErr::PolicyMismatch);
        }
        Ok(())
    }
}

fn validate_relayers(relayers: &[Pubkey], threshold: u8) -> Result<()> {
    require!(
        !relayers.is_empty() && relayers.len() <= MAX_RELAYERS,
        BridgeErr::InvalidRelayerSet
    );
    for (i, r) in relayers.iter().enumerate() {
        require!(!relayers[..i].contains(r), BridgeErr::DuplicateRelayer);
    }
    require!(
        threshold >= 1 && (threshold as usize) <= relayers.len(),
        BridgeErr::InvalidThreshold
    );
    Ok(())
}

// -- Args --

#[derive(AnchorSerialize, AnchorDeserialize, Clone)]
pub struct VerdictArgs {
    /// 0 preview, 1 preprod, 2 mainnet.
    pub network: u8,
    /// TravelRuleGate code version (must be >= 12).
    pub code_version: u16,
    /// Midnight TravelRuleGate contract address (32 bytes).
    pub source_contract: [u8; 32],
    /// Transfer id inside the gate.
    pub transfer_id: [u8; 32],
    /// 1 PASS, 2 FAIL.
    pub verdict: u8,
    /// Funds released on Midnight (only valid with PASS).
    pub released: bool,
    /// Gate reason code (0 = none; 4 = sanctions listed, etc.).
    pub reason: u8,
    /// Rule-pack hash (no salt, no personal data).
    pub policy_hash: [u8; 32],
    /// Root of the public sanctions list used for screening.
    pub sanctions_list_root: [u8; 32],
    /// Unix seconds until which the sanctions snapshot is valid.
    pub sanctions_valid_until: i64,
    /// Midnight transaction that sealed the verdict.
    pub midnight_tx_hash: [u8; 32],
    /// Midnight block height of that transaction.
    pub midnight_block: u64,
    /// sha256 of the canonical `dpo2u.travel-rule-verdict/1` JSON.
    pub digest: [u8; 32],
    /// Optional opaque x402 payment reference: sha256 of the settlement tx
    /// signature as its base58 UTF-8 string; all zeros when absent.
    pub payment_ref: [u8; 32],
}

// -- Accounts --

#[account]
#[derive(InitSpace)]
pub struct BridgeConfig {
    pub admin: Pubkey,
    #[max_len(MAX_RELAYERS)]
    pub relayers: Vec<Pubkey>,
    pub threshold: u8,
    pub max_verdict_age_secs: i64,
    pub paused: bool,
    pub verdict_count: u64,
    pub bump: u8,
}

#[account]
#[derive(InitSpace)]
pub struct VerdictRecord {
    pub network: u8,
    pub code_version: u16,
    pub source_contract: [u8; 32],
    pub transfer_id: [u8; 32],
    pub verdict: u8,
    pub released: bool,
    pub reason: u8,
    pub policy_hash: [u8; 32],
    pub sanctions_list_root: [u8; 32],
    pub sanctions_valid_until: i64,
    pub midnight_tx_hash: [u8; 32],
    pub midnight_block: u64,
    pub digest: [u8; 32],
    pub payment_ref: [u8; 32],
    pub recorded_at: i64,
    pub recorded_by: Pubkey,
    pub quorum: u8,
    pub revoked_at: Option<i64>,
    pub revoke_reason: u8,
    pub bump: u8,
}

#[derive(Accounts)]
pub struct Initialize<'info> {
    #[account(mut)]
    pub admin: Signer<'info>,
    #[account(
        init,
        payer = admin,
        space = 8 + BridgeConfig::INIT_SPACE,
        seeds = [b"config"],
        bump
    )]
    pub config: Account<'info, BridgeConfig>,
    pub system_program: Program<'info, System>,
}

#[derive(Accounts)]
pub struct AdminOnly<'info> {
    pub admin: Signer<'info>,
    #[account(
        mut,
        seeds = [b"config"],
        bump = config.bump,
        has_one = admin @ BridgeErr::Unauthorized
    )]
    pub config: Account<'info, BridgeConfig>,
}

#[derive(Accounts)]
pub struct TransferAdmin<'info> {
    pub admin: Signer<'info>,
    pub new_admin: Signer<'info>,
    #[account(
        mut,
        seeds = [b"config"],
        bump = config.bump,
        has_one = admin @ BridgeErr::Unauthorized
    )]
    pub config: Account<'info, BridgeConfig>,
}

#[derive(Accounts)]
#[instruction(args: VerdictArgs)]
pub struct RecordVerdict<'info> {
    #[account(mut)]
    pub payer: Signer<'info>,
    #[account(mut, seeds = [b"config"], bump = config.bump)]
    pub config: Account<'info, BridgeConfig>,
    #[account(
        init,
        payer = payer,
        space = 8 + VerdictRecord::INIT_SPACE,
        seeds = [b"verdict", args.source_contract.as_ref(), args.transfer_id.as_ref()],
        bump
    )]
    pub verdict: Account<'info, VerdictRecord>,
    pub system_program: Program<'info, System>,
}

#[derive(Accounts)]
pub struct RevokeVerdict<'info> {
    pub admin: Signer<'info>,
    #[account(
        seeds = [b"config"],
        bump = config.bump,
        has_one = admin @ BridgeErr::Unauthorized
    )]
    pub config: Account<'info, BridgeConfig>,
    #[account(
        mut,
        seeds = [b"verdict", verdict.source_contract.as_ref(), verdict.transfer_id.as_ref()],
        bump = verdict.bump
    )]
    pub verdict: Account<'info, VerdictRecord>,
}

#[derive(Accounts)]
pub struct AssertPass<'info> {
    #[account(seeds = [b"config"], bump = config.bump)]
    pub config: Account<'info, BridgeConfig>,
    #[account(
        seeds = [b"verdict", verdict.source_contract.as_ref(), verdict.transfer_id.as_ref()],
        bump = verdict.bump
    )]
    pub verdict: Account<'info, VerdictRecord>,
}

// -- Events --

#[event]
pub struct RelayersUpdated {
    pub admin: Pubkey,
    pub relayers: Vec<Pubkey>,
    pub threshold: u8,
}

#[event]
pub struct PausedSet {
    pub paused: bool,
}

#[event]
pub struct VerdictRecorded {
    pub source_contract: [u8; 32],
    pub transfer_id: [u8; 32],
    pub verdict: u8,
    pub reason: u8,
    pub policy_hash: [u8; 32],
    pub digest: [u8; 32],
    pub midnight_tx_hash: [u8; 32],
    pub quorum: u8,
    pub recorded_at: i64,
}

#[event]
pub struct VerdictRevoked {
    pub source_contract: [u8; 32],
    pub transfer_id: [u8; 32],
    pub reason: u8,
    pub revoked_at: i64,
}

// -- Errors --

#[error_code]
pub enum BridgeErr {
    #[msg("relayer set must have 1..=7 entries")]
    InvalidRelayerSet,
    #[msg("duplicate relayer in set")]
    DuplicateRelayer,
    #[msg("threshold must be between 1 and the number of relayers")]
    InvalidThreshold,
    #[msg("max verdict age must be positive")]
    InvalidMaxAge,
    #[msg("only the admin can do this")]
    Unauthorized,
    #[msg("bridge is paused")]
    Paused,
    #[msg("relayer account passed without a signature")]
    RelayerNotSigner,
    #[msg("signer is not a registered relayer")]
    UnknownRelayer,
    #[msg("relayer quorum not reached")]
    QuorumNotReached,
    #[msg("network must be 0 preview, 1 preprod or 2 mainnet")]
    InvalidNetwork,
    #[msg("TravelRuleGate code version below 12 is refused (LGPD keyed screening)")]
    GateTooOld,
    #[msg("verdict must be 1 PASS or 2 FAIL")]
    InvalidVerdict,
    #[msg("released=true requires a PASS verdict")]
    ReleasedWithoutPass,
    #[msg("digest of the canonical verdict is required")]
    EmptyDigest,
    #[msg("Midnight tx hash is required")]
    EmptyMidnightAnchor,
    #[msg("verdict already revoked")]
    AlreadyRevoked,
    #[msg("verdict was revoked")]
    VerdictRevoked,
    #[msg("verdict is not PASS")]
    VerdictNotPass,
    #[msg("sanctions snapshot expired")]
    SanctionsSnapshotExpired,
    #[msg("verdict older than the allowed window")]
    VerdictTooOld,
    #[msg("verdict was produced under a different rule pack")]
    PolicyMismatch,
    #[msg("verdict comes from a different Midnight network")]
    NetworkMismatch,
}
