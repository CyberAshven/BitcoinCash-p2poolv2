// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

use super::channel::Coinbase;
use super::device::VERSION_ROLLING_MASK;
use super::miners::payout_script;
use super::*;
use crate::sv2_cpu_miner::wire;
use crate::sv2_cpu_miner::work::Work;
use binary_sv2::{B032, B064K, Deserialize, Seq0255, Sv2Option, U256};
use bitcoin::block::Header;
use bitcoin::consensus::deserialize;
use bitcoin::hashes::{Hash, sha256d};
use bitcoin::hex::{DisplayHex, FromHex};
use common_messages_sv2::{MESSAGE_TYPE_SETUP_CONNECTION_SUCCESS, SetupConnectionSuccess};
use mining_sv2::{
    MESSAGE_TYPE_MINING_SET_NEW_PREV_HASH, MESSAGE_TYPE_NEW_EXTENDED_MINING_JOB,
    MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL_SUCCESS, NewExtendedMiningJob,
    OpenExtendedMiningChannel, OpenExtendedMiningChannelSuccess, SetNewPrevHash,
    SubmitSharesExtended,
};
use std::sync::Arc;

/// Regtest's nBits: half of all hashes meet it.
const REGTEST_NBITS: u32 = 0x207f_ffff;
/// A difficulty every hash meets.
const ANY_HASH: f64 = 1e-12;

const COINBASE_PREFIX: &[u8] = b"before the extranonce";
const COINBASE_SUFFIX: &[u8] = b"after the extranonce";
const EXTRANONCE_PREFIX: [u8; 4] = [0xa1, 0xa2, 0xa3, 0xa4];
const MERKLE_BRANCH: [u8; 32] = [0x44; 32];

fn options(groups: Vec<MinerGroup>) -> SplitOptions {
    SplitOptions {
        listen: "127.0.0.1:0".to_string(),
        pools: vec![Pool {
            address: "127.0.0.1:1".to_string(),
            authority_public_key: None,
        }],
        groups,
        network: BchShareNetwork::Chipnet,
        payout_key_hash: Some([0x22; 20]),
        hashrate: 1.0e12,
        device_difficulty: ANY_HASH,
        turn: Duration::from_millis(50),
        log: None,
        report_interval: Duration::from_secs(60),
    }
}

fn sha256d(bytes: &[u8]) -> [u8; 32] {
    sha256d::Hash::hash(bytes).to_byte_array()
}

/// A job of `channel_id` on a previous block of ascending bytes.
fn current_job(channel_id: u32) -> CurrentJob {
    CurrentJob {
        work: Work {
            channel_id,
            job_id: 3,
            version: 0x2000_0000,
            prev_hash: std::array::from_fn(|index| index as u8),
            merkle_root: Arc::new(Coinbase {
                before_extranonce: vec![0xc1, 0xc2],
                after_extranonce: vec![0xd1, 0xd2],
                merkle_path: vec![MERKLE_BRANCH],
                version_rolling: true,
            }),
            ntime: 1_700_000_000,
            nbits: REGTEST_NBITS,
            target: [0xff; 32],
        },
        connection: 0,
        received: Instant::now(),
    }
}

#[test]
fn a_group_is_a_count_and_a_part() {
    assert_eq!(
        "40x0.7".parse(),
        Ok(MinerGroup {
            count: 40,
            part: 0.7
        })
    );
}

#[test]
fn a_group_without_miners_is_refused() {
    assert!("0x0.7".parse::<MinerGroup>().is_err());
}

#[test]
fn a_group_without_a_part_is_refused() {
    assert!("40x0".parse::<MinerGroup>().is_err());
}

#[test]
fn a_group_without_an_x_is_refused() {
    assert!("40".parse::<MinerGroup>().is_err());
}

/// The parts need not make 1: they are parts of what they add up to.
#[test]
fn the_miners_of_all_groups_share_the_whole_hashrate() {
    let groups = vec![
        MinerGroup {
            count: 1,
            part: 2.0,
        },
        MinerGroup {
            count: 2,
            part: 1.0,
        },
    ];

    let miners = miners(&options(groups)).unwrap();

    let parts: Vec<f64> = miners.iter().map(|miner| miner.part).collect();
    assert_eq!(parts, [0.5, 0.25, 0.25]);
}

#[test]
fn the_miners_are_dealt_to_the_nodes_in_turn() {
    let mut options = options(vec![MinerGroup {
        count: 3,
        part: 1.0,
    }]);
    options.pools.push(Pool {
        address: "127.0.0.1:2".to_string(),
        authority_public_key: None,
    });

    let miners = miners(&options).unwrap();

    let pools: Vec<&str> = miners
        .iter()
        .map(|miner| miner.pool.address.as_str())
        .collect();
    assert_eq!(pools, ["127.0.0.1:1", "127.0.0.1:2", "127.0.0.1:1"]);
}

/// Two miners have different payout and share addresses, and with a key hash
/// the payouts go to P2SH addresses.
#[test]
fn every_miner_has_addresses_of_its_own() {
    let miners = miners(&options(vec![MinerGroup {
        count: 2,
        part: 1.0,
    }]))
    .unwrap();

    assert!(miners[0].payout_address.starts_with("bchtest:p"));
    assert_ne!(miners[0].payout_address, miners[1].payout_address);
    assert!(miners[0].share_address.starts_with("tp2pool:q"));
    assert_ne!(miners[0].share_address, miners[1].share_address);
}

/// Without a key hash the payouts go to P2PKH addresses.
#[test]
fn without_a_key_hash_a_miner_is_paid_at_nobodys_address() {
    let mut options = options(vec![MinerGroup {
        count: 1,
        part: 1.0,
    }]);
    options.payout_key_hash = None;

    let miners = miners(&options).unwrap();

    assert!(miners[0].payout_address.starts_with("bchtest:q"));
}

#[test]
fn the_payout_script_drops_the_number_and_asks_for_the_key() {
    let script = payout_script(200, [0x22; 20]);

    assert_eq!(
        script.as_bytes().to_lower_hex_string(),
        format!("02c8007576a914{}88ac", "22".repeat(20))
    );
}

#[test]
fn the_turns_of_a_miner_are_its_part_and_spread_evenly() {
    let mut turns = Turns::new(vec![0.5, 0.25, 0.25]);

    let first_eight: Vec<Option<usize>> = (0..8).map(|_| turns.next(|_| true)).collect();

    assert_eq!(
        first_eight,
        [0, 1, 2, 0, 0, 1, 2, 0].map(Some),
        "four, two and two of eight"
    );
}

/// A miner without a job gets no turn, and takes no turns in a row to catch
/// up when it is back.
#[test]
fn a_miner_without_a_job_is_passed_over() {
    let mut turns = Turns::new(vec![0.5, 0.5]);

    let while_away: Vec<Option<usize>> = (0..3).map(|_| turns.next(|miner| miner == 1)).collect();
    let when_back: Vec<Option<usize>> = (0..4).map(|_| turns.next(|_| true)).collect();

    assert_eq!(while_away, [Some(1), Some(1), Some(1)]);
    assert_eq!(when_back, [Some(0), Some(1), Some(0), Some(1)]);
}

#[test]
fn nobody_has_a_turn_when_no_miner_has_a_job() {
    assert_eq!(Turns::new(vec![1.0]).next(|_| false), None);
}

#[test]
fn difficulty_one_is_the_target_of_the_first_block() {
    let target = bitcoin::Target::from_compact(bitcoin::CompactTarget::from_consensus(0x1d00_ffff));

    assert_eq!(target_of_difficulty(1.0), target.to_le_bytes());
}

#[test]
fn a_difficulty_and_its_target_are_the_same_work() {
    let target = bitcoin::Target::from_le_bytes(target_of_difficulty(32.5));

    assert!((target.difficulty_float() - 32.5).abs() < 1e-9);
}

#[test]
fn a_difficulty_no_target_reaches_takes_every_hash() {
    assert_eq!(target_of_difficulty(ANY_HASH), [0xff; 32]);
}

#[test]
fn a_device_gets_its_difficulty_once_it_authorized() {
    let mut device = Device::new(32.0);

    let subscribed = device.answer(r#"{"id":1,"method":"mining.subscribe","params":["cgminer"]}"#);
    let ready_before = device.is_ready();
    let authorized = device.answer(r#"{"id":"a","method":"mining.authorize","params":["x","y"]}"#);

    assert_eq!(
        subscribed.messages[0]["result"][1], "0000",
        "extranonce1, two bytes"
    );
    assert_eq!(subscribed.messages[0]["result"][2], 4, "extranonce2_size");
    assert!(!ready_before);
    assert_eq!(authorized.messages[0]["id"], "a");
    assert_eq!(authorized.messages[0]["result"], true);
    assert_eq!(authorized.messages[1]["method"], "mining.set_difficulty");
    assert_eq!(authorized.messages[1]["params"][0], 32.0);
    assert!(device.is_ready());
}

#[test]
fn a_device_may_roll_the_version_bits_of_bip_320_only() {
    let mut device = Device::new(1.0);

    let answer = device.answer(
        r#"{"id":1,"method":"mining.configure","params":[["version-rolling","minimum-difficulty"],{"version-rolling.mask":"ffffffff"}]}"#,
    );

    let result = &answer.messages[0]["result"];
    assert_eq!(result["version-rolling"], true);
    assert_eq!(result["version-rolling.mask"], "1fffe000");
    assert_eq!(result["minimum-difficulty"], false);
}

/// Stratum V1 writes the previous hash in turned words, numbers as eight hex
/// digits, and the coinbase as the two halves around the extranonce.
#[test]
fn a_job_is_written_as_stratum_v1_has_it() {
    let mut device = Device::new(1.0);

    let notify = device.notify(0, current_job(7));

    let parameters = &notify["params"];
    assert_eq!(parameters[0], "00000001");
    assert_eq!(
        parameters[1],
        "0302010007060504\
         0b0a09080f0e0d0c\
         1312111017161514\
         1b1a19181f1e1d1c"
    );
    assert_eq!(parameters[2], "c1c20001", "with the number of the turn");
    assert_eq!(parameters[3], "d1d2");
    assert_eq!(parameters[4], json!(["44".repeat(32)]));
    assert_eq!(parameters[5], "20000000");
    assert_eq!(parameters[6], "207fffff");
    assert_eq!(parameters[7], "6553f100");
    assert_eq!(parameters[8], true);
}

#[test]
fn the_first_job_drops_what_the_device_had() {
    let mut device = Device::new(ANY_HASH);

    assert_eq!(device.notify(0, current_job(1))["params"][8], json!(true));
}

#[test]
fn another_miners_job_on_the_same_block_keeps_the_work_in_flight() {
    let mut device = Device::new(ANY_HASH);
    device.notify(0, current_job(1));

    assert_eq!(device.notify(1, current_job(2))["params"][8], json!(false));
}

#[test]
fn a_job_on_a_new_block_drops_the_work_in_flight() {
    let mut device = Device::new(ANY_HASH);
    device.notify(0, current_job(1));
    let mut job = current_job(1);
    job.work.prev_hash = [0x55; 32];

    assert_eq!(device.notify(0, job)["params"][8], json!(true));
}

/// A miner's job given out twice is new work the second time.
#[test]
fn the_same_job_has_another_coinbase_in_its_next_turn() {
    let mut device = Device::new(1.0);

    let first = device.notify(0, current_job(7));
    let second = device.notify(0, current_job(7));

    assert_ne!(first["params"][2], second["params"][2]);
}

#[test]
fn a_solution_goes_to_the_miner_whose_turn_it_was() {
    let mut device = Device::new(ANY_HASH);
    device.notify(4, current_job(7));
    device.notify(5, current_job(8));

    let answer = device.answer(
        r#"{"id":9,"method":"mining.submit","params":["x","00000001","00000000","6553f100","00000000"]}"#,
    );

    let (miner, solution) = answer.found.unwrap();
    assert_eq!(answer.messages[0]["result"], true);
    assert_eq!(miner, 4);
    assert!(solution.worth_submitting);
}

#[test]
fn a_solution_for_a_job_never_given_is_refused() {
    let mut device = Device::new(ANY_HASH);

    let answer = device.answer(
        r#"{"id":9,"method":"mining.submit","params":["x","00000001","00000000","6553f100","00000000"]}"#,
    );

    assert!(answer.found.is_none());
    assert_eq!(answer.messages[0]["error"][0], 21);
}

#[test]
fn a_solution_below_the_devices_difficulty_is_refused() {
    let mut device = Device::new(1.0e12);
    device.notify(0, current_job(7));

    let answer = device.answer(
        r#"{"id":9,"method":"mining.submit","params":["x","00000001","00000000","6553f100","00000000"]}"#,
    );

    assert!(answer.found.is_none());
    assert_eq!(answer.messages[0]["error"][0], 23);
}

#[test]
fn a_line_that_is_no_request_is_refused() {
    let answer = Device::new(1.0).answer("not json");

    assert_eq!(answer.messages[0]["error"][0], 20);
}

/// A stand-in node: open the extended channel, hand out one regtest job, and
/// return the header of the first submission, put together as Stratum V2
/// defines it.
async fn serve_one_extended_job(listener: TcpListener) -> Header {
    let (stream, _) = listener.accept().await.unwrap();
    let (mut reader, mut writer) = wire::split(stream, None);
    reader.next().await.unwrap();
    writer
        .send(
            wire::encode(
                SetupConnectionSuccess {
                    used_version: 2,
                    flags: 0,
                },
                MESSAGE_TYPE_SETUP_CONNECTION_SUCCESS,
                false,
            )
            .unwrap(),
        )
        .await
        .unwrap();
    let mut open = reader.next().await.unwrap();
    let open = OpenExtendedMiningChannel::from_bytes(&mut open.payload).unwrap();
    assert_eq!(open.min_extranonce_size, 8);
    writer
        .send(
            wire::encode(
                OpenExtendedMiningChannelSuccess {
                    request_id: open.request_id,
                    channel_id: 7,
                    target: U256::new(&[0xff; 32]).unwrap(),
                    extranonce_size: 8,
                    extranonce_prefix: B032::new(&EXTRANONCE_PREFIX).unwrap(),
                    group_channel_id: 0,
                },
                MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL_SUCCESS,
                false,
            )
            .unwrap(),
        )
        .await
        .unwrap();
    writer
        .send(
            wire::encode(
                NewExtendedMiningJob {
                    channel_id: 7,
                    job_id: 1,
                    ntime_start: Sv2Option::new(None),
                    version: 0x2000_0000,
                    version_rolling_allowed: true,
                    merkle_path: Seq0255::new(vec![U256::new(&MERKLE_BRANCH).unwrap()]).unwrap(),
                    coinbase_tx_prefix: B064K::new(COINBASE_PREFIX).unwrap(),
                    coinbase_tx_suffix: B064K::new(COINBASE_SUFFIX).unwrap(),
                },
                MESSAGE_TYPE_NEW_EXTENDED_MINING_JOB,
                true,
            )
            .unwrap(),
        )
        .await
        .unwrap();
    writer
        .send(
            wire::encode(
                SetNewPrevHash {
                    channel_id: 7,
                    job_id: 1,
                    prev_hash: U256::new(&[0x77; 32]).unwrap(),
                    ntime_start: 1_700_000_000,
                    nbits: REGTEST_NBITS,
                },
                MESSAGE_TYPE_MINING_SET_NEW_PREV_HASH,
                true,
            )
            .unwrap(),
        )
        .await
        .unwrap();
    let mut submit = reader.next().await.unwrap();
    let submit = SubmitSharesExtended::from_bytes(&mut submit.payload).unwrap();
    assert_eq!((submit.channel_id, submit.job_id), (7, 1));
    let coinbase = [
        COINBASE_PREFIX,
        &EXTRANONCE_PREFIX,
        submit.extranonce.as_bytes(),
        COINBASE_SUFFIX,
    ]
    .concat();
    let merkle_root = sha256d(&[sha256d(&coinbase), MERKLE_BRANCH].concat());
    let header = [
        submit.version.to_le_bytes().as_slice(),
        &[0x77; 32],
        &merkle_root,
        &submit.ntime.to_le_bytes(),
        &REGTEST_NBITS.to_le_bytes(),
        &submit.nonce.to_le_bytes(),
    ]
    .concat();
    deserialize(&header).unwrap()
}

/// A stand-in device: subscribe, take the first job, roll a version bit and
/// the nonce until a hash meets the network target, and submit it. Returns
/// the header it hashed, put together as Stratum V1 defines it.
async fn mine_one_job(address: std::net::SocketAddr) -> Header {
    let (read_half, mut writer) = TcpStream::connect(address).await.unwrap().into_split();
    let mut lines = BufReader::new(read_half).lines();
    writer
        .write_all(
            concat!(
                r#"{"id":1,"method":"mining.configure","params":[["version-rolling"],{"version-rolling.mask":"1fffe000"}]}"#,
                "\n",
                r#"{"id":2,"method":"mining.subscribe","params":["cgminer/4.11.1"]}"#,
                "\n",
                r#"{"id":3,"method":"mining.authorize","params":["worker","x"]}"#,
                "\n",
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    let mut next = async || -> Value {
        serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap()
    };
    assert_eq!(next().await["result"]["version-rolling"], true);
    let subscribed = next().await;
    assert_eq!(next().await["result"], true);
    assert_eq!(next().await["method"], "mining.set_difficulty");
    let notify = next().await;
    assert_eq!(notify["method"], "mining.notify");
    let text = |index: usize| notify["params"][index].as_str().unwrap();
    let bytes = |index: usize| Vec::from_hex(text(index)).unwrap();
    let number = |index: usize| u32::from_str_radix(text(index), 16).unwrap();
    let extranonce2 = [0x01, 0x02, 0x03, 0x04];
    let coinbase = [
        bytes(2),
        Vec::from_hex(subscribed["result"][1].as_str().unwrap()).unwrap(),
        extranonce2.to_vec(),
        bytes(3),
    ]
    .concat();
    let branch = Vec::from_hex(notify["params"][4][0].as_str().unwrap()).unwrap();
    let merkle_root = sha256d(&[sha256d(&coinbase).to_vec(), branch].concat());
    let version_bits = 0x0000_2000;
    let header = |nonce: u32| -> Header {
        let bytes = [
            (number(5) | version_bits).to_le_bytes().as_slice(),
            &[0x77; 32],
            &merkle_root,
            &number(7).to_le_bytes(),
            &number(6).to_le_bytes(),
            &nonce.to_le_bytes(),
        ]
        .concat();
        deserialize(&bytes).unwrap()
    };
    let solved = (0..u32::MAX)
        .map(header)
        .find(|header| header.target().is_met_by(header.block_hash()))
        .unwrap();
    let submit = json!({
        "id": 4,
        "method": "mining.submit",
        "params": [
            "worker",
            text(0),
            extranonce2.to_lower_hex_string(),
            text(7),
            format!("{:08x}", solved.nonce),
            format!("{version_bits:08x}")
        ]
    });
    writer
        .write_all(format!("{submit}\n").as_bytes())
        .await
        .unwrap();
    solved
}

/// The header the device hashed is the header the node puts together from
/// the submission: every byte crossed from one protocol to the other.
#[tokio::test]
async fn what_the_device_solved_reaches_the_node() {
    let node = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut options = options(vec![MinerGroup {
        count: 1,
        part: 1.0,
    }]);
    options.pools[0].address = node.local_addr().unwrap().to_string();
    let device = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let device_address = device.local_addr().unwrap();
    let node = tokio::spawn(serve_one_extended_job(node));

    let (hashed, received) = tokio::select! {
        ended = split(&options, device) => panic!("the tool ended: {ended:?}"),
        both = async { tokio::join!(mine_one_job(device_address), node) } => both,
    };

    let received = received.unwrap();
    assert_eq!(received, hashed);
    assert_eq!(
        received.version.to_consensus() as u32 & VERSION_ROLLING_MASK,
        0x0000_2000
    );
    assert!(received.target().is_met_by(received.block_hash()));
}
