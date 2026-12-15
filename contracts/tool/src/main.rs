//! Operator tool for the Kasman prize pool covenants (`contracts/KasmanPool.sil` v2,
//! `contracts/KasmanPool_v1.sil` for months before `v2From`) and the on-chain collection.
//!
//!   kasman-pool keygen                                                       (secret key, pubkey, addresses)
//!   kasman-pool pools   <oracle-pubkey> <mainnet|testnet> <treasury> <first YYYY-MM> <months> [--v2-from YYYY-MM]
//!                       > worker/pools.json
//!   kasman-pool payout  <mainnet|testnet> <api-url> <settlement.json>          (env ORACLE_KEY)
//!   kasman-pool deploy  <mainnet|testnet> <api-url> <oracle-pubkey> <treasury> [--pool-treasury <treasury>] [--dry-run]
//!                       > src/lib/onchain.json                                 (env DEPLOY_KEY)
//!   kasman-pool treasury <mainnet|testnet> <api-url> <to-address>              (env TREASURY_KEY)
//!
//! `<treasury>` = a Kaspa address, or a 64-hex pubkey meaning the Treasury.sil contract of that
//! owner (NFT mints and royalties). It is baked into every v2 pool address: changing it changes
//! all of them (and the rewards ledger template, so `deploy` must use the same one: it defaults
//! to its NFT treasury, which must be a P2SH address or an owner pubkey).
//! `--v2-from` (default: the first month) keeps older months on v1 with their old addresses.
//!
//! `deploy`, `treasury` and `payout` (when the REST API refuses) write signed transactions
//! (Safe JSON) that `node scripts/broadcast.mjs` sends.
//!
//! `payout` reads the settlement the Worker publishes (`GET /api/month/:m/settlement`),
//! recomputes the pool and next month's pool from the oracle key and the treasury and refuses
//! a settlement that does not match, signs, spends every pool UTXO of that month (v2: payout
//! 45/27/18 + treasury, or rollover to next month), runs each input through the script engine
//! locally and only then broadcasts. The oracle key never leaves the operator's machine.
//! It refuses to do anything unless the settlement says `"payoutsEnabled": true` (the Worker's
//! `PAYOUTS_ENABLED` switch, wrangler.jsonc `vars`).

// Some builders are only used by the tests.
#[allow(dead_code)]
mod collection;
mod deploy;
mod pool;

use kaspa_addresses::{Address, Prefix};
use kaspa_consensus_core::config::params::{MAINNET_PARAMS, Params, TESTNET_PARAMS};
use kaspa_consensus_core::tx::{MutableTransaction, ScriptPublicKey, Transaction, TransactionId, TransactionOutpoint, UtxoEntry};
use kaspa_txscript::{pay_to_address_script, pay_to_script_hash_script};
use pool::{PAYOUT, Pool, ROLLOVER, Settle};
use secp256k1::{Keypair, Message, SecretKey};
use serde_json::{Value, json};

type Res<T> = Result<T, String>;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let run = || -> Res<()> {
        let mut args: Vec<&str> = args.iter().map(String::as_str).collect();
        let dry_run = take_flag(&mut args, "--dry-run");
        let v2_from = take_option(&mut args, "--v2-from")?;
        let pool_treasury = take_option(&mut args, "--pool-treasury")?;
        match args.as_slice() {
            ["keygen"] => {
                let kp = Keypair::new_global(&mut secp256k1::rand::thread_rng());
                let pubkey = kp.x_only_public_key().0.serialize();
                println!("secret key (ORACLE_KEY / DEPLOY_KEY / TREASURY_KEY)={}", hex(&kp.secret_bytes()));
                println!("pubkey={}", hex(&pubkey));
                println!("testnet address={}", Address::new(Prefix::Testnet, kaspa_addresses::Version::PubKey, &pubkey));
                println!("mainnet address={}", Address::new(Prefix::Mainnet, kaspa_addresses::Version::PubKey, &pubkey));
                Ok(())
            }
            ["pools", oracle, net, treasury, first, months] => pools_cmd(oracle, net, treasury, first, months, v2_from.unwrap_or(first)),
            ["payout", net, api, settlement] => payout(net, api, settlement),
            ["treasury", net, api, to] => treasury_cmd(net, api, to),
            ["deploy", net, api, oracle, treasury_owner] => deploy_cmd(net, api, oracle, treasury_owner, pool_treasury, dry_run),
            _ => Err("usage: see the comment at the top of contracts/tool/src/main.rs".into()),
        }
    };
    if let Err(e) = run() {
        eprintln!("error: {e}");
        std::process::exit(1);
    }
}

fn take_flag(args: &mut Vec<&str>, flag: &str) -> bool {
    let found = args.contains(&flag);
    args.retain(|a| *a != flag);
    found
}

fn take_option<'a>(args: &mut Vec<&'a str>, name: &str) -> Res<Option<&'a str>> {
    let Some(i) = args.iter().position(|a| *a == name) else { return Ok(None) };
    let value = *args.get(i + 1).ok_or_else(|| format!("{name} needs a value"))?;
    args.drain(i..i + 2);
    Ok(Some(value))
}

fn network(name: &str) -> Res<(Prefix, &'static Params)> {
    match name {
        "mainnet" => Ok((Prefix::Mainnet, &MAINNET_PARAMS)),
        "testnet" => Ok((Prefix::Testnet, &TESTNET_PARAMS)),
        _ => Err(format!("unknown network {name}")),
    }
}

fn parse_month(month: &str) -> Res<(i32, u32)> {
    let (y, m) = month.split_once('-').ok_or("month must be YYYY-MM")?;
    let (y, m) = (y.parse().map_err(|_| "bad year")?, m.parse().map_err(|_| "bad month")?);
    if !(1..=12).contains(&m) {
        return Err("bad month".into());
    }
    Ok((y, m))
}

/// Month id baked into the contract, e.g. "2026-10" -> 202610.
fn month_id(month: &str) -> Res<i64> {
    let (y, m) = parse_month(month)?;
    Ok(y as i64 * 100 + m as i64)
}

/// `<treasury>`: a Kaspa address of `prefix`, or the 64-hex owner pubkey of a Treasury.sil contract.
fn parse_treasury(s: &str, prefix: Prefix) -> Res<ScriptPublicKey> {
    if s.len() == 64 && s.chars().all(|c| c.is_ascii_hexdigit()) {
        return Ok(pay_to_script_hash_script(&collection::bytecode(&collection::treasury(unhex32(s)?)?)));
    }
    let address = Address::try_from(s).map_err(|e| format!("treasury: {e}"))?;
    if address.prefix != prefix {
        return Err("treasury address is on another network".into());
    }
    Ok(pay_to_address_script(&address))
}

/// Script hash of a P2SH script public key (`OP_BLAKE2B <32 bytes> OP_EQUAL`).
fn p2sh_hash(spk: &ScriptPublicKey) -> Option<[u8; 32]> {
    let s = spk.script();
    (s.len() == 35 && s[0] == 0xaa && s[1] == 0x20 && s[34] == 0x87).then(|| s[2..34].try_into().unwrap())
}

fn address_of(spk: &ScriptPublicKey, prefix: Prefix) -> Res<Address> {
    kaspa_txscript::extract_script_pub_key_address(spk, prefix).map_err(|e| e.to_string())
}

/// The pool of `month` as `pools.json` lists it: v1 before `v2_from`, v2 from it on.
fn pool_for(oracle: [u8; 32], month: i64, v2_from: i64, treasury: &ScriptPublicKey) -> Pool {
    if month < v2_from { Pool::v1(oracle, month) } else { Pool::v2(oracle, month, treasury.clone()) }
}

fn pools_cmd(oracle: &str, net: &str, treasury: &str, first: &str, months: &str, v2_from: &str) -> Res<()> {
    let oracle = unhex32(oracle)?;
    let (prefix, _) = network(net)?;
    let treasury = parse_treasury(treasury, prefix)?;
    let months: u32 = months.parse().map_err(|_| "months must be a number")?;
    let v2 = month_id(v2_from)?;
    let mut month = month_id(first)?;
    let mut pools = serde_json::Map::new();
    for _ in 0..months {
        let name = format!("{}-{:02}", month / 100, month % 100);
        pools.insert(name, json!(pool_for(oracle, month, v2, &treasury).address(prefix)?.to_string()));
        month = pool::next_month(month);
    }
    let out = json!({
        "network": net,
        "oracle": hex(&oracle),
        "treasury": address_of(&treasury, prefix)?.to_string(),
        "v2From": v2_from,
        "pools": pools,
    });
    println!("{}", serde_json::to_string_pretty(&out).unwrap());
    Ok(())
}

fn str_field<'a>(v: &'a Value, name: &str) -> Res<&'a str> {
    v[name].as_str().ok_or_else(|| format!("settlement.{name} missing"))
}

fn address_field(v: &Value, name: &str, prefix: Prefix) -> Res<Address> {
    let a = Address::try_from(str_field(v, name)?).map_err(|e| format!("settlement.{name}: {e}"))?;
    if a.prefix != prefix {
        return Err(format!("settlement.{name} is on another network"));
    }
    Ok(a)
}

fn fetch_utxos(api: &str, pool: &Address, spk: &ScriptPublicKey) -> Res<Vec<(TransactionOutpoint, UtxoEntry)>> {
    let utxos = ureq::get(&format!("{api}/addresses/{pool}/utxos")).call().map_err(|e| e.to_string())?.into_json::<Value>().map_err(|e| e.to_string())?;
    utxos
        .as_array()
        .ok_or("bad utxo response")?
        .iter()
        .map(|u| -> Res<_> {
            let txid: TransactionId = u["outpoint"]["transactionId"].as_str().ok_or("txid")?.parse().map_err(|_| "txid")?;
            let index = u["outpoint"]["index"].as_u64().ok_or("index")? as u32;
            let e = &u["utxoEntry"];
            let amount = e["amount"].as_str().and_then(|a| a.parse().ok()).ok_or("amount")?;
            let daa = e["blockDaaScore"].as_str().and_then(|a| a.parse().ok()).unwrap_or(0);
            Ok((TransactionOutpoint::new(txid, index), UtxoEntry::new(amount, spk.clone(), daa, false, None)))
        })
        .collect()
}

/// The Worker's `PAYOUTS_ENABLED` switch, copied into the settlement as `payoutsEnabled`. Anything
/// but `true` (false, missing in an older settlement.json, a string) stops `payout` before it signs,
/// so nothing is sent and the pool keeps every UTXO.
fn check_payouts_enabled(s: &Value) -> Res<()> {
    if s["payoutsEnabled"].as_bool() == Some(true) {
        return Ok(());
    }
    let month = s["month"].as_str().unwrap_or("?");
    Err(format!(
        "payouts are disabled for {month}: settlement.payoutsEnabled is {} (Worker PAYOUTS_ENABLED is not \"true\"). \
         Nothing was signed or sent. Set PAYOUTS_ENABLED to \"true\", redeploy, download a fresh settlement and retry.",
        s.get("payoutsEnabled").map_or("missing".to_string(), |v| v.to_string())
    ))
}

fn payout(net: &str, api: &str, settlement_path: &str) -> Res<()> {
    let (prefix, params) = network(net)?;
    let s: Value = serde_json::from_str(&std::fs::read_to_string(settlement_path).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
    // First of all: no key is read, nothing is signed or sent while the Worker's switch is off.
    check_payouts_enabled(&s)?;
    let key = SecretKey::from_slice(&unhex(&std::env::var("ORACLE_KEY").map_err(|_| "set ORACLE_KEY")?)?).map_err(|e| e.to_string())?;
    let kp = Keypair::from_secret_key(secp256k1::SECP256K1, &key);
    let oracle = kp.x_only_public_key().0.serialize();

    let month = month_id(str_field(&s, "month")?)?;
    let root = unhex32(str_field(&s, "root")?)?;
    let version = s["version"].as_u64().unwrap_or(1);

    let (pool, txs) = match version {
        1 => {
            let winner_addr = address_field(&s, "winner", prefix)?;
            let winner = pay_to_address_script(&winner_addr);
            let pool = Pool::v1(oracle, month);
            let artifact = pool.artifact()?;
            let sig = kp.sign_schnorr(Message::from_digest(pool::digest_v1(month, &root, &winner))).serialize();
            let utxos = check_pool(&s, &pool, prefix, api)?;
            println!("v1 pool: {} UTXOs, {} sompi, all to {winner_addr}", utxos.len(), utxos.iter().map(|u| u.1.amount).sum::<u64>());
            let mut txs = vec![];
            for chunk in pool::plan(utxos, pool::MAX_INPUTS_V1) {
                let draft = pool::build_v1(&artifact, &sig, &winner, &root, &chunk, 0)?;
                let tx = pool::build_v1(&artifact, &sig, &winner, &root, &chunk, pool::fee_for(&draft, params)?)?;
                pool::verify(&tx)?;
                txs.push(tx);
            }
            (pool, txs)
        }
        2 => {
            let treasury = pay_to_address_script(&address_field(&s, "treasury", prefix)?);
            let pool = Pool::v2(oracle, month, treasury.clone());
            let next = pool.next();
            if address_field(&s, "rolloverTo", prefix)? != next.address(prefix)? {
                return Err(format!("settlement.rolloverTo is not next month's v2 pool {}", next.address(prefix)?));
            }
            let next = next.spk()?;
            let (kind, dests) = match str_field(&s, "action")? {
                "rollover" => (ROLLOVER, [next.clone(), next.clone(), next.clone()]),
                "payout" => {
                    let recipients = s["recipients"].as_array().ok_or("settlement.recipients missing")?;
                    let mut dests = [next.clone(), next.clone(), next.clone()];
                    for (i, r) in recipients.iter().enumerate() {
                        if i >= 3 || r["rank"].as_u64() != Some(i as u64 + 1) {
                            return Err("settlement.recipients must be ranks 1..3 in order".into());
                        }
                        if !r["address"].is_null() {
                            dests[i] = pay_to_address_script(&address_field(r, "address", prefix)?);
                        }
                    }
                    if dests[0] == next {
                        return Err("a payout needs a 1st place".into());
                    }
                    (PAYOUT, dests)
                }
                a => return Err(format!("unknown settlement.action {a}")),
            };
            let sig = kp.sign_schnorr(Message::from_digest(pool::digest_v2(month, kind, &root, &dests))).serialize();
            let settle = Settle { kind, dests: dests.clone(), root, sig };
            let utxos = check_pool(&s, &pool, prefix, api)?;
            let total: u64 = utxos.iter().map(|u| u.1.amount).sum();
            println!("v2 pool: {} UTXOs, {total} sompi, {}", utxos.len(), if kind == PAYOUT { "payout" } else { "rollover" });
            if kind == PAYOUT {
                let [a, b, c, t] = pool::shares(total)?;
                for (i, (d, v)) in dests.iter().zip([a, b, c]).enumerate() {
                    println!("  {}: ~{v} sompi to {}{}", i + 1, address_of(d, prefix)?, if *d == next { " (unfilled: next month)" } else { "" });
                }
                println!("  treasury: ~{t} sompi to {}", address_of(&treasury, prefix)?);
            } else {
                println!("  all (minus fee) to {}", address_of(&next, prefix)?);
            }
            let txs = pool::plan(utxos, pool::MAX_INPUTS).iter().map(|chunk| pool::finalize_v2(&pool, &settle, chunk, params)).collect::<Res<Vec<_>>>()?;
            (pool, txs)
        }
        v => return Err(format!("unknown settlement.version {v}")),
    };
    let _ = pool;
    broadcast(net, api, &txs)
}

/// Recomputes the pool address and checks it against the settlement (wrong oracle key,
/// treasury or version would otherwise sign for an empty address), then reads its UTXOs.
fn check_pool(s: &Value, pool: &Pool, prefix: Prefix, api: &str) -> Res<Vec<(TransactionOutpoint, UtxoEntry)>> {
    let address = pool.address(prefix)?;
    if let Some(listed) = s["pool"].as_str()
        && listed != address.to_string()
    {
        return Err(format!("settlement.pool {listed} is not this key's pool {address} (other ORACLE_KEY, treasury or version?)"));
    }
    println!("pool {address}");
    let utxos = fetch_utxos(api, &address, &pool.spk()?)?;
    if utxos.is_empty() {
        return Err(format!("the pool {address} is empty"));
    }
    Ok(utxos)
}

fn broadcast(net: &str, api: &str, txs: &[MutableTransaction<Transaction>]) -> Res<()> {
    let mut unsent = vec![];
    for tx in txs {
        let body = json!({ "transaction": rest_tx(&tx.tx), "allowOrphan": false });
        match ureq::post(&format!("{api}/transactions")).send_json(body) {
            Ok(res) => println!("sent: {}", res.into_string().unwrap_or_default()),
            Err(e) => {
                let why = match e {
                    ureq::Error::Status(code, r) => format!("{code}: {}", r.into_string().unwrap_or_default()),
                    e => e.to_string(),
                };
                eprintln!("REST API refused the transaction ({why})");
                let entries = tx.entries.iter().map(|e| e.clone().ok_or_else(|| "missing UTXO entry".to_string())).collect::<Res<Vec<_>>>()?;
                unsent.push(deploy::Built { tx: tx.tx.clone(), entries }.safe_json());
            }
        }
    }
    if !unsent.is_empty() {
        // Some REST APIs (testnet-10) do not take version-1 fields: send through a node instead.
        std::fs::write("payout-txs.json", serde_json::to_string_pretty(&unsent).unwrap()).map_err(|e| e.to_string())?;
        let sdk_network = if net == "mainnet" { "mainnet" } else { "testnet-10" };
        println!("wrote payout-txs.json ({} transactions). Broadcast: node scripts/broadcast.mjs contracts/tool/payout-txs.json {sdk_network}", unsent.len());
    }
    Ok(())
}

/// Genesis of the NFT collection, rewards ledger and token (see deploy.rs). `--dry-run` uses a
/// throwaway key and a made-up funding UTXO: same templates, other covenant IDs, nothing to send.
fn deploy_cmd(net: &str, api: &str, oracle: &str, treasury: &str, pool_treasury: Option<&str>, dry_run: bool) -> Res<()> {
    let (prefix, params) = network(net)?;
    // Pool treasury: same as `pools` (default: the NFT treasury).
    let pool_treasury = parse_treasury(pool_treasury.unwrap_or(treasury), prefix)?;
    let treasury = p2sh_hash(&parse_treasury(treasury, prefix)?).ok_or("the NFT treasury must be a P2SH address (Treasury.sil) or its owner pubkey")?;
    let oracle = unhex32(oracle)?;
    let deployer = if dry_run {
        Keypair::new_global(&mut secp256k1::rand::thread_rng())
    } else {
        let key = SecretKey::from_slice(&unhex(&std::env::var("DEPLOY_KEY").map_err(|_| "set DEPLOY_KEY")?)?).map_err(|e| e.to_string())?;
        Keypair::from_secret_key(secp256k1::SECP256K1, &key)
    };
    let address = Address::new(prefix, kaspa_addresses::Version::PubKey, &deployer.x_only_public_key().0.serialize());
    let spk = pay_to_address_script(&address);
    let funding = if dry_run {
        (TransactionOutpoint::new(TransactionId::from_bytes([1; 32]), 0), UtxoEntry::new(100 * collection::SOMPI_PER_KAS as u64, spk, 0, false, None))
    } else {
        let utxos = ureq::get(&format!("{api}/addresses/{address}/utxos")).call().map_err(|e| e.to_string())?.into_json::<Value>().map_err(|e| e.to_string())?;
        let best = utxos
            .as_array()
            .ok_or("bad utxo response")?
            .iter()
            .filter_map(|u| {
                let amount: u64 = u["utxoEntry"]["amount"].as_str()?.parse().ok()?;
                let txid: TransactionId = u["outpoint"]["transactionId"].as_str()?.parse().ok()?;
                Some((TransactionOutpoint::new(txid, u["outpoint"]["index"].as_u64()? as u32), amount))
            })
            .max_by_key(|u| u.1)
            .ok_or_else(|| format!("no UTXOs at the deploy address {address}"))?;
        (best.0, UtxoEntry::new(best.1, spk, 0, false, None))
    };
    let sdk_network = if net == "mainnet" { "mainnet" } else { "testnet-10" };
    let d = deploy::deploy(sdk_network, prefix, params, &deployer, funding, treasury, oracle, &pool_treasury)?;
    let mut config = d.config;
    config["deployed"] = json!(!dry_run);
    println!("{}", serde_json::to_string_pretty(&config).unwrap());
    if dry_run {
        let txs: Vec<Value> = d.txs.iter().map(|t| t.safe_json()).collect();
        std::fs::write("deploy-txs.dry-run.json", serde_json::to_string_pretty(&txs).unwrap()).map_err(|e| e.to_string())?;
        eprintln!("dry run: {} genesis transactions verified, written to deploy-txs.dry-run.json (not signed by a funded key: do not send)", d.txs.len());
    } else {
        let txs: Vec<Value> = d.txs.iter().map(|t| t.safe_json()).collect();
        std::fs::write("deploy-txs.json", serde_json::to_string_pretty(&txs).unwrap()).map_err(|e| e.to_string())?;
        eprintln!("deployer {address}: wrote deploy-txs.json ({} transactions). Broadcast: node scripts/broadcast.mjs deploy-txs.json {sdk_network}", txs.len());
    }
    Ok(())
}

/// Withdraws everything the Treasury holds (NFT mints, royalties) to `to`.
fn treasury_cmd(net: &str, api: &str, to: &str) -> Res<()> {
    let (prefix, params) = network(net)?;
    let key = SecretKey::from_slice(&unhex(&std::env::var("TREASURY_KEY").map_err(|_| "set TREASURY_KEY")?)?).map_err(|e| e.to_string())?;
    let owner = Keypair::from_secret_key(secp256k1::SECP256K1, &key);
    let to = Address::try_from(to).map_err(|e| e.to_string())?;
    if to.prefix != prefix {
        return Err("destination address is on another network".into());
    }
    let redeem = collection::bytecode(&collection::treasury(owner.x_only_public_key().0.serialize())?);
    let treasury = kaspa_txscript::extract_script_pub_key_address(&pay_to_script_hash_script(&redeem), prefix).map_err(|e| e.to_string())?;
    let utxos = ureq::get(&format!("{api}/addresses/{treasury}/utxos")).call().map_err(|e| e.to_string())?.into_json::<Value>().map_err(|e| e.to_string())?;
    let utxos: Vec<(TransactionOutpoint, u64)> = utxos
        .as_array()
        .ok_or("bad utxo response")?
        .iter()
        .filter_map(|u| {
            let txid: TransactionId = u["outpoint"]["transactionId"].as_str()?.parse().ok()?;
            Some((TransactionOutpoint::new(txid, u["outpoint"]["index"].as_u64()? as u32), u["utxoEntry"]["amount"].as_str()?.parse().ok()?))
        })
        .collect();
    if utxos.is_empty() {
        return Err(format!("the treasury {treasury} is empty"));
    }
    let total: u64 = utxos.iter().map(|u| u.1).sum();
    let txs = deploy::treasury_withdraw(params, &owner, &utxos, pay_to_address_script(&to))?;
    let json: Vec<Value> = txs.iter().map(|t| t.safe_json()).collect();
    std::fs::write("treasury-txs.json", serde_json::to_string_pretty(&json).unwrap()).map_err(|e| e.to_string())?;
    let sdk_network = if net == "mainnet" { "mainnet" } else { "testnet-10" };
    println!("treasury {treasury}: {} UTXOs, {total} sompi to {to}. Wrote treasury-txs.json ({} transactions). Broadcast: node scripts/broadcast.mjs contracts/tool/treasury-txs.json {sdk_network}", utxos.len(), txs.len());
    Ok(())
}

/// Transaction in the api.kaspa.org `SubmitTxModel` shape.
fn rest_tx(tx: &Transaction) -> Value {
    json!({
        "version": tx.version,
        "inputs": tx.inputs.iter().map(|i| json!({
            "previousOutpoint": { "transactionId": i.previous_outpoint.transaction_id.to_string(), "index": i.previous_outpoint.index },
            "signatureScript": hex(&i.signature_script),
            "sequence": i.sequence,
            "sigOpCount": 0,
            "computeBudget": i.compute_commit.compute_budget().unwrap_or(0),
        })).collect::<Vec<_>>(),
        "outputs": tx.outputs.iter().map(|o| json!({
            "amount": o.value,
            "scriptPublicKey": { "version": o.script_public_key.version(), "scriptPublicKey": hex(o.script_public_key.script()) },
        })).collect::<Vec<_>>(),
        "lockTime": tx.lock_time,
        "subnetworkId": tx.subnetwork_id.to_string(),
        "gas": 0,
        "payload": "",
    })
}

fn hex(b: &[u8]) -> String {
    faster_hex::hex_string(b)
}
fn unhex(s: &str) -> Res<Vec<u8>> {
    let mut out = vec![0; s.len() / 2];
    faster_hex::hex_decode(s.trim().as_bytes(), &mut out).map_err(|_| format!("bad hex {s}"))?;
    Ok(out)
}
fn unhex32(s: &str) -> Res<[u8; 32]> {
    unhex(s)?.try_into().map_err(|_| "expected 32 bytes".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn payout_needs_payouts_enabled() {
        assert!(check_payouts_enabled(&json!({ "month": "2027-01", "payoutsEnabled": true })).is_ok());
        for s in [
            json!({ "month": "2027-01", "payoutsEnabled": false }),
            json!({ "month": "2027-01" }),
            json!({ "month": "2027-01", "payoutsEnabled": "true" }),
        ] {
            let e = check_payouts_enabled(&s).unwrap_err();
            assert!(e.contains("payouts are disabled for 2027-01") && e.contains("Nothing was signed"), "{e}");
        }
    }

    #[test]
    fn month_id_is_yyyymm() {
        assert_eq!(month_id("2026-10").unwrap(), 202610);
        assert!(month_id("2026-13").is_err());
    }

    #[test]
    fn treasury_is_an_address_or_a_treasury_owner() {
        let owner = "11".repeat(32);
        let t = parse_treasury(&owner, Prefix::Testnet).unwrap();
        assert!(address_of(&t, Prefix::Testnet).unwrap().to_string().starts_with("kaspatest:p"), "Treasury.sil is P2SH");
        let a = Address::new(Prefix::Testnet, kaspa_addresses::Version::PubKey, &[7; 32]).to_string();
        assert_eq!(address_of(&parse_treasury(&a, Prefix::Testnet).unwrap(), Prefix::Testnet).unwrap().to_string(), a);
        assert!(parse_treasury(&a, Prefix::Mainnet).is_err(), "other network");
        // deploy's NFT treasury: the owner pubkey and its P2SH address are the same contract.
        let by_address = parse_treasury(&address_of(&t, Prefix::Testnet).unwrap().to_string(), Prefix::Testnet).unwrap();
        assert_eq!(p2sh_hash(&by_address), Some(collection::treasury_hash([0x11; 32]).unwrap()));
        assert_eq!(p2sh_hash(&parse_treasury(&a, Prefix::Testnet).unwrap()), None, "a wallet is not a Treasury contract");
    }

    #[test]
    fn pools_switch_to_v2_at_v2_from() {
        let t = parse_treasury(&"11".repeat(32), Prefix::Testnet).unwrap();
        let o = [2u8; 32];
        let v2 = month_id("2027-01").unwrap();
        assert!(pool_for(o, 202612, v2, &t).treasury.is_none());
        assert!(pool_for(o, 202701, v2, &t).treasury.is_some());
        let a = pool_for(o, 202701, v2, &t).address(Prefix::Mainnet).unwrap();
        let b = pool_for(o, 202702, v2, &t).address(Prefix::Mainnet).unwrap();
        assert_ne!(a, b, "each month has its own address");
        let other = parse_treasury(&"22".repeat(32), Prefix::Testnet).unwrap();
        assert_ne!(pool_for(o, 202701, v2, &other).address(Prefix::Mainnet).unwrap(), a, "the treasury is part of the address");
    }
}
