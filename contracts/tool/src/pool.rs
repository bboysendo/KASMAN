//! KasmanPool covenants: v2 (`contracts/KasmanPool.sil`, months from `v2From` in
//! `worker/pools.json`) and the frozen v1 (`contracts/KasmanPool_v1.sil`, older months, kept
//! until their addresses are empty). Compilation, addresses, what the oracle signs, transaction
//! builders and the checks the tool runs before broadcasting.

use kaspa_addresses::{Address, Prefix};
use kaspa_consensus_core::config::params::Params;
use kaspa_consensus_core::hashing::sighash::SigHashReusedValuesUnsync;
use kaspa_consensus_core::mass::MassCalculator;
use kaspa_consensus_core::subnets::SUBNETWORK_ID_NATIVE;
use kaspa_consensus_core::tx::{
    MutableTransaction, ScriptPublicKey, Transaction, TransactionInput, TransactionOutpoint, TransactionOutput, UtxoEntry,
    VerifiableTransaction,
};
use kaspa_txscript::caches::Cache;
use kaspa_txscript::script_builder::ScriptBuilder;
use kaspa_txscript::{EngineCtx, EngineFlags, TxScriptEngine, pay_to_script_hash_script};
use sha2::{Digest, Sha256};
use silverscript_abi::{ArtifactValue, SilAbiArtifact, encode_contract_entry_sig_script};
use silverscript_lang::compiler::{CompileOptions, compile_to_sil_abi_artifact_with_options};

pub const SOURCE_V1: &str = include_str!("../../KasmanPool_v1.sil");
pub const SOURCE_V2: &str = include_str!("../../KasmanPool.sil");

/// Same values as the constants in KasmanPool.sil (checked by `constants_match_the_contract`).
pub const MAX_INPUTS: usize = 16;
/// Miner fee cap: 0.005 KAS + 0.001 KAS per input (normal fee ~0.0001-0.0012 KAS, see `limits`).
pub const FEE_BASE: u64 = 500_000;
pub const FEE_PER_INPUT: u64 = 100_000;
pub const PAYOUT: i64 = 1;
pub const ROLLOVER: i64 = 2;
/// 1st / 2nd / 3rd in percent of everything paid out (50/30/20 of 90 %); the treasury keeps the rest.
pub const SHARES: [u64; 3] = [45, 27, 18];

/// v1 pays one output; each input checks only its own signature.
pub const MAX_INPUTS_V1: usize = 40;
pub const BUDGET_V1: u16 = 20;
/// Compute budget per input (10,000 script units each, see `limits` test): input 0 runs the
/// loop and the signature check, the others only compare one script.
pub const LEADER_BUDGET: u16 = 11;
pub const JOIN_BUDGET: u16 = 1;
/// Mempool standardness cap on each mass dimension (compute, transient, storage).
pub const MAX_STANDARD_MASS: u64 = 100_000;

pub type Res<T> = Result<T, String>;

/// One month's pool: `treasury == None` is v1.
#[derive(Clone)]
pub struct Pool {
    pub oracle: [u8; 32],
    pub month: i64,
    pub treasury: Option<ScriptPublicKey>,
}

impl Pool {
    pub fn v1(oracle: [u8; 32], month: i64) -> Self {
        Pool { oracle, month, treasury: None }
    }
    pub fn v2(oracle: [u8; 32], month: i64, treasury: ScriptPublicKey) -> Self {
        Pool { oracle, month, treasury: Some(treasury) }
    }
    /// Same oracle and treasury, the following month.
    pub fn next(&self) -> Self {
        Pool { month: next_month(self.month), ..self.clone() }
    }
    pub fn artifact(&self) -> Res<SilAbiArtifact> {
        let mut args = vec![ArtifactValue::Bytes(self.oracle.to_vec()), ArtifactValue::Int(self.month)];
        let source = match &self.treasury {
            None => SOURCE_V1,
            Some(t) => {
                args.push(ArtifactValue::Bytes(spk_bytes(t)));
                SOURCE_V2
            }
        };
        compile_to_sil_abi_artifact_with_options(source, &args, CompileOptions::default()).map_err(|e| e.to_string())
    }
    pub fn redeem(&self) -> Res<Vec<u8>> {
        Ok(redeem_script(&self.artifact()?))
    }
    pub fn spk(&self) -> Res<ScriptPublicKey> {
        Ok(pay_to_script_hash_script(&self.redeem()?))
    }
    pub fn address(&self, prefix: Prefix) -> Res<Address> {
        kaspa_txscript::extract_script_pub_key_address(&self.spk()?, prefix).map_err(|e| e.to_string())
    }
}

pub fn redeem_script(artifact: &SilAbiArtifact) -> Vec<u8> {
    artifact.contracts["KasmanPool"].compiled.bytecode.clone()
}

/// 202612 -> 202701.
pub fn next_month(month: i64) -> i64 {
    if month % 100 == 12 { (month / 100 + 1) * 100 + 1 } else { month + 1 }
}

/// Script public key as `tx.outputs[i].scriptPubKey` sees it: version (big endian) + script.
pub fn spk_bytes(spk: &ScriptPublicKey) -> Vec<u8> {
    spk.version().to_be_bytes().into_iter().chain(spk.script().iter().copied()).collect()
}

/// What the v1 oracle signs (`message` in KasmanPool_v1.sil).
pub fn digest_v1(month: i64, root: &[u8; 32], winner: &ScriptPublicKey) -> [u8; 32] {
    let mut m = b"kasman-payout".to_vec();
    m.extend_from_slice(&month.to_le_bytes());
    m.extend_from_slice(root);
    m.extend_from_slice(&spk_bytes(winner));
    Sha256::digest(&m).into()
}

/// What the v2 oracle signs (`message` in KasmanPool.sil). Each destination is hashed on its
/// own: script public keys have variable length, so their boundaries cannot be shifted.
pub fn digest_v2(month: i64, kind: i64, root: &[u8; 32], dests: &[ScriptPublicKey; 3]) -> [u8; 32] {
    let mut m = b"kasman-pool-v2".to_vec();
    m.extend_from_slice(&month.to_le_bytes());
    m.extend_from_slice(&kind.to_le_bytes());
    m.extend_from_slice(root);
    for d in dests {
        m.extend_from_slice(&Sha256::digest(spk_bytes(d)));
    }
    Sha256::digest(&m).into()
}

/// Exactly the contract's arithmetic: 1st, 2nd, 3rd, treasury (keeps the rounding).
pub fn shares(total: u64) -> Res<[u64; 4]> {
    if total > i64::MAX as u64 / 100 {
        return Err("amount too large for the contract's int64 arithmetic".into());
    }
    let [a, b, c] = SHARES.map(|s| total * s / 100);
    Ok([a, b, c, total - a - b - c])
}

/// Most a v2 transaction with `inputs` inputs may leave to the miner.
pub fn fee_cap(inputs: usize) -> u64 {
    FEE_BASE + FEE_PER_INPUT * inputs as u64
}

/// A signed v2 settlement: payout (3 winners, unfilled places = next month's pool) or rollover
/// (`dests` all = next month's pool, by the tool's convention).
#[derive(Clone)]
pub struct Settle {
    pub kind: i64,
    pub dests: [ScriptPublicKey; 3],
    pub root: [u8; 32],
    pub sig: [u8; 64],
}

fn push_redeem(artifact: &SilAbiArtifact) -> Res<Vec<u8>> {
    Ok(ScriptBuilder::with_flags(engine_flags()).add_data(&redeem_script(artifact)).map_err(|e| e.to_string())?.drain())
}

pub fn settle_sig_script(artifact: &SilAbiArtifact, s: &Settle) -> Res<Vec<u8>> {
    let args = [
        ArtifactValue::Bytes(s.sig.to_vec()),
        ArtifactValue::Int(s.kind),
        ArtifactValue::Bytes(spk_bytes(&s.dests[0])),
        ArtifactValue::Bytes(spk_bytes(&s.dests[1])),
        ArtifactValue::Bytes(spk_bytes(&s.dests[2])),
        ArtifactValue::Bytes(s.root.to_vec()),
    ];
    let mut script = encode_contract_entry_sig_script(artifact, "KasmanPool", "settle", &args).map_err(|e| e.to_string())?;
    script.extend(push_redeem(artifact)?);
    Ok(script)
}

pub fn join_sig_script(artifact: &SilAbiArtifact) -> Res<Vec<u8>> {
    let mut script = encode_contract_entry_sig_script(artifact, "KasmanPool", "join", &[]).map_err(|e| e.to_string())?;
    script.extend(push_redeem(artifact)?);
    Ok(script)
}

/// Outputs of a settlement paying out `distributable` (inputs minus fee).
pub fn settle_outputs(s: &Settle, treasury: &ScriptPublicKey, distributable: u64) -> Res<Vec<TransactionOutput>> {
    Ok(match s.kind {
        PAYOUT => {
            let v = shares(distributable)?;
            let to = [&s.dests[0], &s.dests[1], &s.dests[2], treasury];
            (0..4).map(|i| TransactionOutput::new(v[i], to[i].clone())).collect()
        }
        ROLLOVER => vec![TransactionOutput::new(distributable, s.dests[0].clone())],
        k => return Err(format!("unknown settlement kind {k}")),
    })
}

/// v2 transaction over `utxos` (all at `artifact`'s address): input 0 settles, the rest join.
pub fn build_v2(
    artifact: &SilAbiArtifact,
    treasury: &ScriptPublicKey,
    s: &Settle,
    utxos: &[(TransactionOutpoint, UtxoEntry)],
    fee: u64,
) -> Res<MutableTransaction<Transaction>> {
    let (lead, join) = (settle_sig_script(artifact, s)?, join_sig_script(artifact)?);
    let inputs = utxos
        .iter()
        .enumerate()
        .map(|(i, (outpoint, _))| {
            let (script, budget) = if i == 0 { (lead.clone(), LEADER_BUDGET) } else { (join.clone(), JOIN_BUDGET) };
            TransactionInput::new_with_compute_budget(*outpoint, script, 0, budget)
        })
        .collect();
    let total: u64 = utxos.iter().map(|(_, e)| e.amount).sum();
    let outputs = settle_outputs(s, treasury, total.checked_sub(fee).ok_or("pool too small to pay the fee")?)?;
    let tx = Transaction::new(1, inputs, outputs, 0, SUBNETWORK_ID_NATIVE, 0, vec![]);
    Ok(MutableTransaction::with_entries(tx, utxos.iter().map(|(_, e)| e.clone()).collect()))
}

/// v1 transaction: everything (minus fee) to `winner`.
pub fn build_v1(
    artifact: &SilAbiArtifact,
    sig: &[u8],
    winner: &ScriptPublicKey,
    root: &[u8; 32],
    utxos: &[(TransactionOutpoint, UtxoEntry)],
    fee: u64,
) -> Res<MutableTransaction<Transaction>> {
    let args = [ArtifactValue::Bytes(sig.to_vec()), ArtifactValue::Bytes(spk_bytes(winner)), ArtifactValue::Bytes(root.to_vec())];
    let mut sig_script = encode_contract_entry_sig_script(artifact, "KasmanPool", "payout", &args).map_err(|e| e.to_string())?;
    sig_script.extend(push_redeem(artifact)?);
    let inputs =
        utxos.iter().map(|(outpoint, _)| TransactionInput::new_with_compute_budget(*outpoint, sig_script.clone(), 0, BUDGET_V1)).collect();
    let total: u64 = utxos.iter().map(|(_, e)| e.amount).sum();
    let output = TransactionOutput::new(total.checked_sub(fee).ok_or("pool too small to pay the fee")?, winner.clone());
    let tx = Transaction::new(1, inputs, vec![output], 0, SUBNETWORK_ID_NATIVE, 0, vec![]);
    Ok(MutableTransaction::with_entries(tx, utxos.iter().map(|(_, e)| e.clone()).collect()))
}

fn engine_flags() -> EngineFlags {
    // Mainnet's sigop price, so `script_units` measures what a node charges.
    EngineFlags { covenants_enabled: true, sigop_script_units: kaspa_consensus_core::mass::Gram(1000).into() }
}

/// Runs input `i` through the script engine like a node would (within its compute budget);
/// returns the script units used.
pub fn run_input(tx: &MutableTransaction<Transaction>, i: usize) -> Res<u64> {
    let vtx = tx.as_verifiable();
    let cache = Cache::new(1_000);
    let reused = SigHashReusedValuesUnsync::new();
    let (input, entry) = vtx.populated_inputs().nth(i).ok_or("no such input")?;
    // Same call as consensus: the input's declared compute budget is a hard limit.
    let limit = input.compute_commit.allowed_script_units();
    let mut vm = TxScriptEngine::from_transaction_input_with_script_units_limit(
        &vtx,
        input,
        i,
        entry,
        EngineCtx::new(&cache).with_reused(&reused),
        engine_flags(),
        limit,
    );
    vm.execute().map_err(|e| format!("input {i}: {e:?}"))?;
    Ok(vm.used_script_units().0)
}

/// Every input through the script engine, within its declared compute budget.
pub fn verify(tx: &MutableTransaction<Transaction>) -> Res<()> {
    for i in 0..tx.tx.inputs.len() {
        run_input(tx, i)?;
    }
    Ok(())
}

#[derive(Debug, Clone, Copy)]
pub struct Masses {
    pub compute: u64,
    pub transient: u64,
    pub storage: u64,
}

impl Masses {
    pub fn max(&self) -> u64 {
        self.compute.max(self.transient).max(self.storage)
    }
}

pub fn masses(tx: &MutableTransaction<Transaction>, params: &Params) -> Res<Masses> {
    let calc = MassCalculator::new_with_consensus_params(params);
    let nc = calc.calc_non_contextual_masses(&tx.tx);
    let c = calc.calc_contextual_masses(&tx.as_verifiable()).ok_or("mass overflow")?;
    Ok(Masses { compute: nc.compute_mass, transient: nc.transient_mass, storage: c.storage_mass })
}

/// 1 sompi per gram is the minimum relay fee rate; pay double so it is not stuck.
pub fn fee_for(tx: &MutableTransaction<Transaction>, params: &Params) -> Res<u64> {
    Ok(2 * masses(tx, params)?.max().max(1))
}

/// Splits `utxos` into as few transactions as `max_inputs` allows, balancing their values (largest
/// first, each to the lightest group) so no transaction is left with a tiny remainder.
pub fn plan(mut utxos: Vec<(TransactionOutpoint, UtxoEntry)>, max_inputs: usize) -> Vec<Vec<(TransactionOutpoint, UtxoEntry)>> {
    if utxos.is_empty() {
        return vec![];
    }
    let groups = utxos.len().div_ceil(max_inputs);
    let base = utxos.len() / groups;
    let extra = utxos.len() % groups;
    let caps: Vec<usize> = (0..groups).map(|g| base + usize::from(g < extra)).collect();
    utxos.sort_by_key(|u| std::cmp::Reverse(u.1.amount));
    let mut out: Vec<Vec<_>> = vec![vec![]; groups];
    let mut sums = vec![0u64; groups];
    for u in utxos {
        let g = (0..groups).filter(|&g| out[g].len() < caps[g]).min_by_key(|&g| sums[g]).unwrap();
        sums[g] += u.1.amount;
        out[g].push(u);
    }
    out
}

/// Builds a v2 transaction with its real fee, checks the fee cap, standard masses and every
/// input's script. Errors say why a transaction would not be accepted.
pub fn finalize_v2(
    pool: &Pool,
    s: &Settle,
    utxos: &[(TransactionOutpoint, UtxoEntry)],
    params: &Params,
) -> Res<MutableTransaction<Transaction>> {
    let treasury = pool.treasury.as_ref().ok_or("v1 pool")?;
    let artifact = pool.artifact()?;
    let draft = build_v2(&artifact, treasury, s, utxos, 0)?;
    let fee = fee_for(&draft, params)?;
    if fee > fee_cap(utxos.len()) {
        return Err(format!("needed fee {fee} sompi is above the contract's cap {}", fee_cap(utxos.len())));
    }
    let tx = build_v2(&artifact, treasury, s, utxos, fee)?;
    let m = masses(&tx, params)?;
    if m.max() > MAX_STANDARD_MASS {
        let total: u64 = utxos.iter().map(|u| u.1.amount).sum();
        return Err(format!(
            "non-standard mass {m:?} for {} inputs / {total} sompi: {}",
            utxos.len(),
            if m.storage > MAX_STANDARD_MASS { "too little value for 4 outputs, roll it over instead" } else { "too many inputs" }
        ));
    }
    verify(&tx)?;
    Ok(tx)
}

#[cfg(test)]
mod tests {
    use super::*;
    use kaspa_consensus_core::config::params::{MAINNET_PARAMS, TESTNET_PARAMS};
    use kaspa_consensus_core::tx::TransactionId;
    use kaspa_txscript::pay_to_address_script;
    use secp256k1::{Keypair, Message};

    const KAS: u64 = 100_000_000;
    const DEC: i64 = 202612;

    fn key() -> Keypair {
        Keypair::new_global(&mut secp256k1::rand::thread_rng())
    }
    fn xonly(k: &Keypair) -> [u8; 32] {
        k.x_only_public_key().0.serialize()
    }
    fn wallet(n: u8) -> ScriptPublicKey {
        pay_to_address_script(&Address::new(Prefix::Testnet, kaspa_addresses::Version::PubKey, &[n; 32]))
    }
    /// Treasury.sil of some owner (what `pools` uses by default).
    fn treasury() -> ScriptPublicKey {
        pay_to_script_hash_script(&crate::collection::bytecode(&crate::collection::treasury([3; 32]).unwrap()))
    }
    fn utxos(pool: &Pool, values: &[u64], seed: u8) -> Vec<(TransactionOutpoint, UtxoEntry)> {
        let spk = pool.spk().unwrap();
        values
            .iter()
            .enumerate()
            .map(|(i, v)| {
                (TransactionOutpoint::new(TransactionId::from_bytes([seed; 32]), i as u32), UtxoEntry::new(*v, spk.clone(), 0, false, None))
            })
            .collect()
    }
    fn sign(k: &Keypair, month: i64, kind: i64, root: &[u8; 32], dests: &[ScriptPublicKey; 3]) -> Settle {
        let sig = k.sign_schnorr(Message::from_digest(digest_v2(month, kind, root, dests))).serialize();
        Settle { kind, dests: dests.clone(), root: *root, sig }
    }
    /// A rejection by the contract's rules, not a malformed transaction.
    fn by_script(r: Res<()>) -> bool {
        r.is_err_and(|e| ["VerifyError", "EvalFalse"].iter().any(|k| e.contains(k)))
    }

    struct World {
        oracle: Keypair,
        pool: Pool,
        treasury: ScriptPublicKey,
        winners: [ScriptPublicKey; 3],
        root: [u8; 32],
    }

    fn world() -> World {
        let oracle = key();
        let treasury = treasury();
        World { pool: Pool::v2(xonly(&oracle), 202701, treasury.clone()), oracle, treasury, winners: [wallet(1), wallet(2), wallet(3)], root: [9; 32] }
    }

    fn payout(w: &World) -> Settle {
        sign(&w.oracle, w.pool.month, PAYOUT, &w.root, &w.winners)
    }

    fn tx(w: &World, s: &Settle, values: &[u64], fee: u64) -> MutableTransaction<Transaction> {
        build_v2(&w.pool.artifact().unwrap(), &w.treasury, s, &utxos(&w.pool, values, 1), fee).unwrap()
    }

    #[test]
    fn constants_match_the_contract() {
        for (name, v) in [("MAX_INPUTS", MAX_INPUTS as u64), ("FEE_BASE", FEE_BASE), ("FEE_PER_INPUT", FEE_PER_INPUT), ("PAYOUT", PAYOUT as u64), ("ROLLOVER", ROLLOVER as u64)] {
            assert!(SOURCE_V2.contains(&format!("int constant {name} = {v};")), "{name} differs from KasmanPool.sil");
        }
        for (i, s) in SHARES.iter().enumerate() {
            assert!(SOURCE_V2.contains(&format!("tx.outputs[{i}].value == total * {s} / 100")), "share {i}");
        }
    }

    #[test]
    fn months_roll_over_the_year() {
        assert_eq!(next_month(202611), 202612);
        assert_eq!(next_month(DEC), 202701);
    }

    /// The frozen copy must give exactly the addresses already in worker/pools.json (testnet).
    #[test]
    fn v1_copy_keeps_the_live_testnet_addresses() {
        let mut oracle = [0u8; 32];
        faster_hex::hex_decode(b"591ececf144fce8c9def60def641db81870270243ef253cf46481d2cc655baa2", &mut oracle).unwrap();
        let addr = |m| Pool::v1(oracle, m).address(Prefix::Testnet).unwrap().to_string();
        assert_eq!(addr(202609), "kaspatest:pqdctkfrafhtchpfsg65t4esyskpds9h7yys45gur44emcjkn5vw5w8px8lps");
        assert_eq!(addr(DEC), "kaspatest:pr8q85rc274lmy4v09lejzza8raf6zqglw04jecd8gmywuve4jqucya92qq52");
        assert_ne!(Pool::v2(oracle, DEC, treasury()).address(Prefix::Testnet).unwrap().to_string(), addr(DEC), "v2 is another address");
    }

    #[test]
    fn v1_still_pays_december_and_can_roll_it_into_january_v2() {
        let k = key();
        let dec = Pool::v1(xonly(&k), DEC);
        let jan = Pool::v2(xonly(&k), 202701, treasury()).spk().unwrap();
        let root = [4; 32];
        let sig = k.sign_schnorr(Message::from_digest(digest_v1(DEC, &root, &jan))).serialize();
        let tx = build_v1(&dec.artifact().unwrap(), &sig, &jan, &root, &utxos(&dec, &[34 * KAS], 1), 10_000).unwrap();
        verify(&tx).unwrap();
    }

    #[test]
    fn payout_pays_45_27_18_and_the_treasury_keeps_the_rest() {
        let w = world();
        let s = payout(&w);
        // 301 KAS + 7 sompi: odd amounts so the rounding lands on the treasury.
        let values = [100 * KAS, 100 * KAS, 101 * KAS + 7];
        let tx = finalize_v2(&w.pool, &s, &utxos(&w.pool, &values, 1), &TESTNET_PARAMS).unwrap();
        let out: Vec<u64> = tx.tx.outputs.iter().map(|o| o.value).collect();
        let total: u64 = out.iter().sum();
        assert_eq!(out[..3], [total * 45 / 100, total * 27 / 100, total * 18 / 100]);
        assert!(out[3] * 10 >= total, "treasury gets at least 10 %");
        assert_eq!(tx.tx.outputs[3].script_public_key, w.treasury);
        assert!(values.iter().sum::<u64>() - total <= fee_cap(3));
    }

    /// The treasury can be a plain wallet (P2PK, e.g. a KasWare address) instead of Treasury.sil.
    #[test]
    fn payout_to_a_wallet_treasury_verifies() {
        let oracle = key();
        let treasury = wallet(4);
        let pool = Pool::v2(xonly(&oracle), 202701, treasury.clone());
        let s = sign(&oracle, pool.month, PAYOUT, &[9; 32], &[wallet(1), wallet(2), wallet(3)]);
        let tx = finalize_v2(&pool, &s, &utxos(&pool, &[150 * KAS, 150 * KAS], 1), &TESTNET_PARAMS).unwrap();
        assert_eq!(tx.tx.outputs[3].script_public_key, treasury);
        let mut other = tx.clone();
        other.tx.outputs[3].script_public_key = wallet(5);
        assert!(by_script(verify(&other)), "another wallet as treasury");
    }

    #[test]
    fn payout_rejections_fail_by_a_script_rule() {
        let w = world();
        let s = payout(&w);
        let values = [100 * KAS, 100 * KAS, 100 * KAS];
        let good = || tx(&w, &s, &values, 10_000);
        verify(&good()).unwrap();
        let bad = |t: MutableTransaction<Transaction>, why: &str| assert!(by_script(verify(&t)), "{why}");

        let mut t = good();
        t.tx.outputs.swap(0, 1);
        bad(t, "1st and 2nd swapped");

        let mut t = good();
        t.tx.outputs[3].value -= 1;
        t.tx.outputs.push(TransactionOutput::new(1, wallet(8)));
        bad(t, "a fifth output");

        let mut t = good();
        t.tx.outputs[3].script_public_key = wallet(8);
        bad(t, "another treasury");

        let mut t = good();
        t.tx.outputs[0].script_public_key = wallet(8);
        bad(t, "a winner the oracle did not sign");

        let mut t = good();
        t.tx.outputs[0].value += 1;
        t.tx.outputs[3].value -= 1;
        bad(t, "1st share off by one sompi");

        let mut t = good();
        t.tx.outputs[2].value -= 1;
        t.tx.outputs[3].value += 1;
        bad(t, "3rd share off by one sompi");

        bad(tx(&w, &s, &values, fee_cap(3) + 1), "fee above the cap");
        verify(&tx(&w, &s, &values, fee_cap(3))).expect("fee at the cap");

        let thief = sign(&w.oracle, w.pool.month, PAYOUT, &w.root, &[wallet(8), w.winners[1].clone(), w.winners[2].clone()]);
        bad(tx(&w, &Settle { dests: w.winners.clone(), ..thief }, &values, 10_000), "signature for other winners");

        bad(tx(&w, &sign(&key(), w.pool.month, PAYOUT, &w.root, &w.winners), &values, 10_000), "signature from another key");
        bad(tx(&w, &Settle { sig: sign(&w.oracle, 202702, PAYOUT, &w.root, &w.winners).sig, ..s.clone() }, &values, 10_000), "other month's signature");
        bad(tx(&w, &Settle { root: [1; 32], ..s.clone() }, &values, 10_000), "other leaderboard root");

        // v1-style signature (message without kind and hashed destinations).
        let v1 = w.oracle.sign_schnorr(Message::from_digest(digest_v1(w.pool.month, &w.root, &w.winners[0]))).serialize();
        bad(tx(&w, &Settle { sig: v1, ..s.clone() }, &values, 10_000), "v1 signature");
    }

    #[test]
    fn payout_and_rollover_signatures_are_not_interchangeable() {
        let w = world();
        let values = [100 * KAS, 100 * KAS];
        // The payout signature replayed as a rollover would send 100 % to the 1st place.
        let as_rollover = Settle { kind: ROLLOVER, ..payout(&w) };
        assert!(by_script(verify(&tx(&w, &as_rollover, &values, 10_000))), "payout signature used for a rollover");
        let next = [w.pool.next().spk().unwrap(), w.pool.next().spk().unwrap(), w.pool.next().spk().unwrap()];
        let rollover = sign(&w.oracle, w.pool.month, ROLLOVER, &w.root, &next);
        verify(&tx(&w, &rollover, &values, 10_000)).expect("rollover");
        let as_payout = Settle { kind: PAYOUT, ..rollover };
        assert!(by_script(verify(&tx(&w, &as_payout, &values, 10_000))), "rollover signature used for a payout");
        let unknown = sign(&w.oracle, w.pool.month, 3, &w.root, &next);
        let mut t = tx(&w, &Settle { kind: ROLLOVER, ..unknown.clone() }, &values, 10_000);
        t.tx.inputs[0].signature_script = settle_sig_script(&w.pool.artifact().unwrap(), &unknown).unwrap();
        assert!(by_script(verify(&t)), "unknown kind");
    }

    #[test]
    fn rollover_moves_everything_to_next_month_without_treasury_cut() {
        let k = key();
        let dec = Pool::v2(xonly(&k), DEC, treasury());
        let jan = dec.next();
        assert_eq!(jan.month, 202701);
        let to = jan.spk().unwrap();
        let s = sign(&k, DEC, ROLLOVER, &[5; 32], &[to.clone(), to.clone(), to.clone()]);
        let values = [KAS, KAS, 3 * KAS];
        let tx = finalize_v2(&dec, &s, &utxos(&dec, &values, 1), &TESTNET_PARAMS).unwrap();
        assert_eq!(tx.tx.outputs.len(), 1);
        assert_eq!(tx.tx.outputs[0].script_public_key, to);
        assert!(5 * KAS - tx.tx.outputs[0].value <= fee_cap(3));
        // Even a single 1 KAS late payment can be rolled over (one output, no small-output mass).
        finalize_v2(&dec, &s, &utxos(&dec, &[KAS], 2), &TESTNET_PARAMS).expect("1 KAS rollover");
        let mut t = tx.clone();
        t.tx.outputs.push(TransactionOutput::new(1, wallet(8)));
        t.tx.outputs[0].value -= 1;
        assert!(by_script(verify(&t)), "rollover with a second output");
    }

    #[test]
    fn unfilled_places_roll_over_to_next_month() {
        let w = world();
        let next = w.pool.next().spk().unwrap();
        // Goal reached with one player: 2nd and 3rd go to next month's pool, treasury still 10 %.
        let s = sign(&w.oracle, w.pool.month, PAYOUT, &w.root, &[w.winners[0].clone(), next.clone(), next.clone()]);
        let tx = finalize_v2(&w.pool, &s, &utxos(&w.pool, &[150 * KAS, 150 * KAS], 1), &TESTNET_PARAMS).unwrap();
        let to_next: u64 = tx.tx.outputs.iter().filter(|o| o.script_public_key == next).map(|o| o.value).sum();
        let total: u64 = tx.tx.outputs.iter().map(|o| o.value).sum();
        assert_eq!(to_next, total * 27 / 100 + total * 18 / 100);
    }

    #[test]
    fn inputs_must_all_be_this_pool_and_led_by_input_0() {
        let w = world();
        let s = payout(&w);
        let artifact = w.pool.artifact().unwrap();
        let mut ins = utxos(&w.pool, &[100 * KAS, 100 * KAS], 1);

        // An input of another month's pool (that input would also need its own oracle signature).
        let other = Pool::v2(w.pool.oracle, 202702, w.treasury.clone());
        ins.push(utxos(&other, &[100 * KAS], 2).remove(0));
        let mut t = build_v2(&artifact, &w.treasury, &s, &ins, 10_000).unwrap();
        t.tx.inputs[2].signature_script = join_sig_script(&other.artifact().unwrap()).unwrap();
        assert!(by_script(run_input(&t, 0).map(|_| ())), "leader rejects an input of another pool");
        assert!(by_script(run_input(&t, 2).map(|_| ())), "the other pool's input refuses to join");

        // A wallet input mixed in.
        let mut ins = utxos(&w.pool, &[100 * KAS, 100 * KAS], 1);
        ins.push((TransactionOutpoint::new(TransactionId::from_bytes([7; 32]), 0), UtxoEntry::new(KAS, wallet(1), 0, false, None)));
        let t = build_v2(&artifact, &w.treasury, &s, &ins, 10_000).unwrap();
        assert!(by_script(run_input(&t, 0).map(|_| ())), "leader rejects a foreign input");

        // Everyone joins, nobody settles.
        let mut t = tx(&w, &s, &[100 * KAS, 100 * KAS], 10_000);
        t.tx.inputs[0].signature_script = join_sig_script(&artifact).unwrap();
        assert!(by_script(run_input(&t, 0).map(|_| ())), "join at input 0");
        // Settle from input 1.
        let mut t = tx(&w, &s, &[100 * KAS, 100 * KAS], 10_000);
        t.tx.inputs[1].signature_script = t.tx.inputs[0].signature_script.clone();
        assert!(by_script(run_input(&t, 1).map(|_| ())), "settle at input 1");

        // More inputs than the loop covers.
        let values = vec![10 * KAS; MAX_INPUTS + 1];
        assert!(by_script(run_input(&tx(&w, &s, &values, 10_000), 0).map(|_| ())), "{} inputs", MAX_INPUTS + 1);
        verify(&tx(&w, &s, &values[..MAX_INPUTS], 10_000)).expect("MAX_INPUTS inputs");
    }

    /// After the first payout the signature is public: anyone can reuse it on payments that
    /// arrive later, but only toward the same 4 destinations, in the same shares.
    #[test]
    fn reused_signature_only_repeats_the_same_split() {
        let w = world();
        let s = payout(&w);
        let late = utxos(&w.pool, &[5 * KAS, 3 * KAS], 7);
        let t = finalize_v2(&w.pool, &s, &late, &TESTNET_PARAMS).expect("late payments, same split");
        assert_eq!(t.tx.outputs.iter().map(|o| o.script_public_key.clone()).collect::<Vec<_>>()[..3], w.winners);
        let mut stolen = t.clone();
        stolen.tx.outputs[1].script_public_key = wallet(8);
        assert!(by_script(verify(&stolen)), "reused signature toward another address");
        let burned = build_v2(&w.pool.artifact().unwrap(), &w.treasury, &s, &late, fee_cap(2) + 1).unwrap();
        assert!(by_script(verify(&burned)), "reused signature burning the pool as fee");
    }

    #[test]
    fn plan_balances_groups() {
        let pool = Pool::v1([1; 32], DEC);
        let groups = plan(utxos(&pool, &vec![KAS; 35], 1), MAX_INPUTS);
        assert_eq!(groups.iter().map(Vec::len).collect::<Vec<_>>(), vec![12, 12, 11]);
        let groups = plan(utxos(&pool, &[50 * KAS, KAS, KAS, KAS], 1), 2);
        let sums: Vec<u64> = groups.iter().map(|g| g.iter().map(|u| u.1.amount).sum()).collect();
        assert_eq!(sums, vec![50 * KAS + KAS, 2 * KAS]);
    }

    /// Measurements behind the constants (run with --nocapture): script size, script units per
    /// input vs the declared budgets, masses, fee vs cap, smallest payable payout.
    #[test]
    fn limits() {
        let w = world();
        let s = payout(&w);
        let artifact = w.pool.artifact().unwrap();
        println!("redeem script {} bytes, settle sigscript {} bytes, join sigscript {} bytes",
            redeem_script(&artifact).len(), settle_sig_script(&artifact, &s).unwrap().len(), join_sig_script(&artifact).unwrap().len());
        println!("{:>6} {:>8} {:>8} {:>9} {:>9} {:>9} {:>9} {:>9}", "inputs", "lead u", "join u", "compute", "transient", "storage", "fee", "cap");
        for n in [1, 2, 4, 8, 12, 16] {
            let values = vec![KAS; n];
            let t = finalize_v2(&w.pool, &s, &utxos(&w.pool, &values, 1), &MAINNET_PARAMS);
            let t = match t {
                Ok(t) => t,
                Err(e) => {
                    println!("{n:>6} payout of {n} KAS not standard: {e}");
                    tx(&w, &s, &vec![100 * KAS; n], 10_000)
                }
            };
            let lead = run_input(&t, 0).unwrap();
            let join = if n > 1 { run_input(&t, 1).unwrap() } else { 0 };
            assert!(lead.div_ceil(10_000) <= LEADER_BUDGET as u64 + 1, "leader budget");
            assert!(join.div_ceil(10_000) <= JOIN_BUDGET as u64 + 1, "join budget");
            let m = masses(&t, &MAINNET_PARAMS).unwrap();
            println!("{n:>6} {lead:>8} {join:>8} {:>9} {:>9} {:>9} {:>9} {:>9}", m.compute, m.transient, m.storage, fee_for(&t, &MAINNET_PARAMS).unwrap(), fee_cap(n));
            assert!(m.compute <= MAX_STANDARD_MASS && m.transient <= MAX_STANDARD_MASS);
            assert!(fee_for(&t, &MAINNET_PARAMS).unwrap() * 3 <= fee_cap(n), "cap leaves >= 3x the normal fee");
        }
        // Smallest single-input payout whose 4 outputs stay under the standard storage mass.
        let (mut lo, mut hi) = (KAS / 100, 100 * KAS);
        while hi - lo > KAS / 100 {
            let mid = (lo + hi) / 2;
            if finalize_v2(&w.pool, &s, &utxos(&w.pool, &[mid], 1), &MAINNET_PARAMS).is_ok() { hi = mid } else { lo = mid }
        }
        println!("smallest payable payout (1 input): {:.2} KAS", hi as f64 / KAS as f64);
        let sixteen = finalize_v2(&w.pool, &s, &utxos(&w.pool, &vec![KAS; 16], 1), &MAINNET_PARAMS);
        println!("16 x 1 KAS payout: {}", if sixteen.is_ok() { "ok" } else { "not standard" });
        assert!(hi <= 5 * KAS, "a 5 KAS pot can be paid out");

        // The declared budgets are what the node enforces: one unit less and the leader fails.
        let mut t = tx(&w, &s, &vec![10 * KAS; MAX_INPUTS], 10_000);
        verify(&t).unwrap();
        let i0 = &t.tx.inputs[0];
        t.tx.inputs[0] = TransactionInput::new_with_compute_budget(i0.previous_outpoint, i0.signature_script.clone(), 0, LEADER_BUDGET - 2);
        assert!(verify(&t).is_err_and(|e| e.contains("ExceededCommittedScriptUnits")), "leader under budget");
    }

    /// How the script grows with MAX_INPUTS (the loop is unrolled).
    #[test]
    fn script_size_by_max_inputs() {
        let w = world();
        for n in [8, 16, 24, 32, 40] {
            let src = SOURCE_V2.replace(&format!("int constant MAX_INPUTS = {MAX_INPUTS};"), &format!("int constant MAX_INPUTS = {n};"));
            let args = [ArtifactValue::Bytes(w.pool.oracle.to_vec()), ArtifactValue::Int(202701), ArtifactValue::Bytes(spk_bytes(&w.treasury))];
            let a = compile_to_sil_abi_artifact_with_options(&src, &args, CompileOptions::default()).unwrap();
            let spk = pay_to_script_hash_script(&redeem_script(&a));
            let ins: Vec<_> = (0..n)
                .map(|i| (TransactionOutpoint::new(TransactionId::from_bytes([1; 32]), i as u32), UtxoEntry::new(10 * KAS, spk.clone(), 0, false, None)))
                .collect();
            let t = build_v2(&a, &w.treasury, &payout(&w), &ins, 10_000).unwrap();
            let lead = run_input(&t, 0).unwrap();
            let m = masses(&t, &MAINNET_PARAMS).unwrap();
            println!("MAX_INPUTS {n:>2}: redeem {:>4} bytes, full tx: leader {lead} units, compute {}, transient {}{}", redeem_script(&a).len(), m.compute, m.transient,
                if m.compute.max(m.transient) > MAX_STANDARD_MASS { "  NOT STANDARD" } else { "" });
        }
    }
}
