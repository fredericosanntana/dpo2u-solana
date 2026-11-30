/**
 * midnight-verdict-bridge — runtime tests (solana-bankrun).
 *
 * Covers: initialize, quorum (1-of-1 and 2-of-3), unknown relayer, gate
 * version floor (v12, LGPD keyed screening), released-without-PASS,
 * duplicate record, assert_pass (PASS / FAIL / revoked / policy mismatch),
 * and admin-only revoke.
 */

import { createHash } from 'node:crypto';
import * as path from 'node:path';

import { describe, it, expect } from 'vitest';
import { startAnchor, type ProgramTestContext } from 'solana-bankrun';
import {
  Keypair,
  PublicKey,
  SystemProgram,
  Transaction,
  TransactionInstruction,
} from '@solana/web3.js';
import { BorshCoder, BN } from '@coral-xyz/anchor';

import idl from '../target/idl/midnight_verdict_bridge.json' assert { type: 'json' };
import { PROGRAM_IDS } from './helpers.js';

const REPO_ROOT = path.resolve(__dirname, '../../');
const PID = PROGRAM_IDS.midnight_verdict_bridge;

const sha = (s: string) => createHash('sha256').update(s).digest();
const arr = (b: Buffer) => Array.from(b);

const [CONFIG] = PublicKey.findProgramAddressSync([Buffer.from('config')], PID);
const verdictPda = (sourceContract: Buffer, transferId: Buffer) =>
  PublicKey.findProgramAddressSync(
    [Buffer.from('verdict'), sourceContract, transferId],
    PID,
  )[0];

const POLICY = sha('dpo2u.travel-rule.rule-pack/br-bcb-520');
const GATE = sha('midnight:preview:travel-rule-gate-v12');

function baseArgs(transferLabel: string, over: Record<string, unknown> = {}) {
  const now = Math.floor(Date.now() / 1000);
  return {
    network: 0,
    code_version: 12,
    source_contract: arr(GATE),
    transfer_id: arr(sha(transferLabel)),
    verdict: 1,
    released: true,
    reason: 0,
    policy_hash: arr(POLICY),
    sanctions_list_root: arr(sha('ofac-sdn-2026-11-29')),
    sanctions_valid_until: new BN(now + 7 * 86400),
    midnight_tx_hash: arr(sha(`mn-tx:${transferLabel}`)),
    midnight_block: new BN(129957),
    digest: arr(sha(`canonical:${transferLabel}`)),
    payment_ref: new Array(32).fill(0),
    ...over,
  };
}

describe('midnight_verdict_bridge — runtime', () => {
  const coder = new BorshCoder(idl as any);

  async function send(ctx: ProgramTestContext, ixs: TransactionInstruction[], signers: Keypair[]) {
    const tx = new Transaction().add(...ixs);
    tx.recentBlockhash = ctx.lastBlockhash;
    tx.feePayer = ctx.payer.publicKey;
    tx.sign(ctx.payer, ...signers);
    return ctx.banksClient.tryProcessTransaction(tx);
  }

  function initIx(admin: PublicKey, relayers: PublicKey[], threshold: number) {
    return new TransactionInstruction({
      programId: PID,
      keys: [
        { pubkey: admin, isSigner: true, isWritable: true },
        { pubkey: CONFIG, isSigner: false, isWritable: true },
        { pubkey: SystemProgram.programId, isSigner: false, isWritable: false },
      ],
      data: coder.instruction.encode('initialize', {
        relayers,
        threshold,
        max_verdict_age_secs: new BN(86400),
      }),
    });
  }

  function recordIx(payer: PublicKey, args: ReturnType<typeof baseArgs>, extra: PublicKey[] = []) {
    const pda = verdictPda(Buffer.from(args.source_contract as number[]), Buffer.from(args.transfer_id as number[]));
    return new TransactionInstruction({
      programId: PID,
      keys: [
        { pubkey: payer, isSigner: true, isWritable: true },
        { pubkey: CONFIG, isSigner: false, isWritable: true },
        { pubkey: pda, isSigner: false, isWritable: true },
        { pubkey: SystemProgram.programId, isSigner: false, isWritable: false },
        ...extra.map((k) => ({ pubkey: k, isSigner: true, isWritable: false })),
      ],
      data: coder.instruction.encode('record_verdict', { args }),
    });
  }

  function assertIx(pda: PublicKey, expectedPolicy: Buffer | null, expectedNetwork: number | null = null) {
    return new TransactionInstruction({
      programId: PID,
      keys: [
        { pubkey: CONFIG, isSigner: false, isWritable: false },
        { pubkey: pda, isSigner: false, isWritable: false },
      ],
      data: coder.instruction.encode('assert_pass', {
        expected_network: expectedNetwork,
        expected_policy_hash: expectedPolicy ? arr(expectedPolicy) : null,
        max_age_secs: null,
      }),
    });
  }

  function revokeIx(admin: PublicKey, pda: PublicKey, reason: number) {
    return new TransactionInstruction({
      programId: PID,
      keys: [
        { pubkey: admin, isSigner: true, isWritable: false },
        { pubkey: CONFIG, isSigner: false, isWritable: false },
        { pubkey: pda, isSigner: false, isWritable: true },
      ],
      data: coder.instruction.encode('revoke_verdict', { reason }),
    });
  }

  async function boot1of1() {
    const ctx = await startAnchor(path.join(REPO_ROOT, 'solana-programs'), [], []);
    const r = await send(ctx, [initIx(ctx.payer.publicKey, [ctx.payer.publicKey], 1)], []);
    expect(r.result, `init failed: ${JSON.stringify(r.meta?.logMessages)}`).toBeNull();
    return ctx;
  }

  it('records a PASS verdict 1-of-1 and stores no per-party identifiers', async () => {
    const ctx = await boot1of1();
    const args = baseArgs('t-pass');
    const r = await send(ctx, [recordIx(ctx.payer.publicKey, args)], []);
    expect(r.result, JSON.stringify(r.meta?.logMessages)).toBeNull();

    const pda = verdictPda(GATE, sha('t-pass'));
    const acc = await ctx.banksClient.getAccount(pda);
    const rec = coder.accounts.decode('VerdictRecord', Buffer.from(acc!.data));
    expect(rec.verdict).toBe(1);
    expect(rec.code_version).toBe(12);
    expect(rec.quorum).toBe(1);
    expect(Buffer.from(rec.digest).equals(sha('canonical:t-pass'))).toBe(true);
    // Minimisation: the record layout has no originator/beneficiary fields.
    expect(Object.keys(rec).some((k) => /originator|beneficiary/i.test(k))).toBe(false);

    const ok = await send(ctx, [assertIx(pda, POLICY)], []);
    expect(ok.result, JSON.stringify(ok.meta?.logMessages)).toBeNull();
  }, 60_000);

  it('refuses gates older than v12', async () => {
    const ctx = await boot1of1();
    const r = await send(ctx, [recordIx(ctx.payer.publicKey, baseArgs('t-v11', { code_version: 11 }))], []);
    expect(r.result).not.toBeNull();
  }, 60_000);

  it('refuses released=true on a FAIL verdict', async () => {
    const ctx = await boot1of1();
    const r = await send(
      ctx,
      [recordIx(ctx.payer.publicKey, baseArgs('t-bad', { verdict: 2, reason: 4, released: true }))],
      [],
    );
    expect(r.result).not.toBeNull();
  }, 60_000);

  it('FAIL verdict is recorded but assert_pass rejects it', async () => {
    const ctx = await boot1of1();
    const args = baseArgs('t-fail', { verdict: 2, reason: 4, released: false });
    expect((await send(ctx, [recordIx(ctx.payer.publicKey, args)], [])).result).toBeNull();
    const pda = verdictPda(GATE, sha('t-fail'));
    expect((await send(ctx, [assertIx(pda, null)], [])).result).not.toBeNull();
  }, 60_000);

  it('cannot record the same transfer twice', async () => {
    const ctx = await boot1of1();
    const args = baseArgs('t-dup');
    expect((await send(ctx, [recordIx(ctx.payer.publicKey, args)], [])).result).toBeNull();
    const again = baseArgs('t-dup', { digest: arr(sha('other')) });
    expect((await send(ctx, [recordIx(ctx.payer.publicKey, again)], [])).result).not.toBeNull();
  }, 60_000);

  it('assert_pass binds to the expected Midnight network', async () => {
    const ctx = await boot1of1();
    const args = baseArgs('t-net'); // network 0 = preview
    expect((await send(ctx, [recordIx(ctx.payer.publicKey, args)], [])).result).toBeNull();
    const pda = verdictPda(GATE, sha('t-net'));
    expect((await send(ctx, [assertIx(pda, null, 2)], [])).result, 'preview verdict must fail a mainnet gate').not.toBeNull();
    expect((await send(ctx, [assertIx(pda, POLICY, 0)], [])).result).toBeNull();
  }, 60_000);

  it('assert_pass rejects a policy mismatch', async () => {
    const ctx = await boot1of1();
    const args = baseArgs('t-pol');
    expect((await send(ctx, [recordIx(ctx.payer.publicKey, args)], [])).result).toBeNull();
    const pda = verdictPda(GATE, sha('t-pol'));
    expect((await send(ctx, [assertIx(pda, sha('another-rule-pack'))], [])).result).not.toBeNull();
  }, 60_000);

  it('2-of-3 quorum: one relayer is not enough, two are; strangers are refused', async () => {
    const ctx = await startAnchor(path.join(REPO_ROOT, 'solana-programs'), [], []);
    const r1 = Keypair.generate();
    const r2 = Keypair.generate();
    const r3 = Keypair.generate();
    expect(
      (await send(ctx, [initIx(ctx.payer.publicKey, [r1.publicKey, r2.publicKey, r3.publicKey], 2)], [])).result,
    ).toBeNull();

    // payer (admin) is not a relayer; only r1 signs -> quorum 1 < 2
    const one = await send(ctx, [recordIx(ctx.payer.publicKey, baseArgs('q-1'), [r1.publicKey])], [r1]);
    expect(one.result).not.toBeNull();

    // stranger signs alongside r1 -> UnknownRelayer
    const stranger = Keypair.generate();
    const bad = await send(
      ctx,
      [recordIx(ctx.payer.publicKey, baseArgs('q-2'), [r1.publicKey, stranger.publicKey])],
      [r1, stranger],
    );
    expect(bad.result).not.toBeNull();

    // r1 + r2 -> ok, quorum 2
    const ok = await send(
      ctx,
      [recordIx(ctx.payer.publicKey, baseArgs('q-3'), [r1.publicKey, r2.publicKey])],
      [r1, r2],
    );
    expect(ok.result, JSON.stringify(ok.meta?.logMessages)).toBeNull();
    const acc = await ctx.banksClient.getAccount(verdictPda(GATE, sha('q-3')));
    expect(coder.accounts.decode('VerdictRecord', Buffer.from(acc!.data)).quorum).toBe(2);
  }, 60_000);

  it('only admin can revoke; a revoked verdict fails assert_pass', async () => {
    const ctx = await boot1of1();
    const args = baseArgs('t-rev');
    expect((await send(ctx, [recordIx(ctx.payer.publicKey, args)], [])).result).toBeNull();
    const pda = verdictPda(GATE, sha('t-rev'));

    const intruder = Keypair.generate();
    expect((await send(ctx, [revokeIx(intruder.publicKey, pda, 1)], [intruder])).result).not.toBeNull();

    expect((await send(ctx, [revokeIx(ctx.payer.publicKey, pda, 1)], [])).result).toBeNull();
    expect((await send(ctx, [assertIx(pda, null)], [])).result).not.toBeNull();
  }, 60_000);
});
