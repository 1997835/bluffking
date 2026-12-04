//! Offline fairness-bundle verification for live (zjh) hands.
//!
//! Two layers:
//!
//! 1. `zjh_bundle_roundtrip` — always runs. Rebuilds a bundle exactly the way
//!    the game server does (`server-integration/zjh/fairness.rs::bundle`), then
//!    proves `pf2_zjh::verify` accepts it and that the proven hands match the
//!    dealt cards. Tampered variants (wrong seed commitment, wrong opening
//!    card) must be rejected.
//!
//! 2. `zjh_live_bundle` — opt-in. Set `BK_ZJH_BUNDLE` to the path of a bundle
//!    fetched from `GET /api/history/cards-fairness?game=zjh&id=<hand_id>` and
//!    `BK_ZJH_EXPECTED` to a JSON file with the independent observations
//!    (`hand_id`, `commit`, `commitments`, `seeds`, `seen` map seat→3 card
//!    strings) recorded from the same hand. The harness proves the bundle is
//!    cryptographically sound *and* that its proven cards match what the
//!    client independently observed.
//!
//! ```text
//! BK_ZJH_BUNDLE=/tmp/bundle.json BK_ZJH_EXPECTED=/tmp/expected.json \
//!   cargo test -p mental-poker --test zjh_bundle_offline -- --nocapture
//! ```

use std::collections::BTreeMap;

use mental_poker::card_id::{id_to_card, card_to_id};
use mental_poker::pf2::LockedDeck;
use mental_poker::pf2_zjh::{self, Bundle as ZjhBundle};
use rand::rngs::OsRng;

fn assemble_bundle(
    master_seed: &[u8; 32],
    hand_id: uuid::Uuid,
    dealt_seats: &[u8],
    client_seeds: &BTreeMap<u8, [u8; 32]>,
    cards_by_seat: &BTreeMap<u8, [u8; 3]>,
    commitments: &BTreeMap<u8, String>,
) -> ZjhBundle {
    // The deck is locked against the derived context uuid (per hand + roster),
    // not the raw hand_id — mirroring server-integration/zjh/fairness.rs.
    let ctx = pf2_zjh::context(hand_id, dealt_seats).expect("valid roster");
    let deck = LockedDeck::new(master_seed, ctx);
    let ids = deck.final_card_ids(client_seeds);
    let mut positions = Vec::new();
    for (seat, cards) in cards_by_seat {
        let slots = pf2_zjh::positions(dealt_seats, *seat).expect("seat must be dealt");
        for (slot, pos) in cards.iter().zip(slots) {
            assert_eq!(ids[pos], card_to_id(id_to_card(*slot).expect("valid card")),
                "assembled cards must come from the final deck order");
            positions.push(pos);
        }
    }
    ZjhBundle {
        scheme: pf2_zjh::SCHEME.into(),
        hand_id,
        commitments: commitments.clone(),
        deck: deck
            .bundle(client_seeds, dealt_seats, &[], &positions, &mut OsRng)
            .expect("bundle generation"),
    }
}

#[test]
fn zjh_bundle_roundtrip() {
    let master_seed = [0x5Au8; 32];
    let hand_id = uuid::Uuid::now_v7();
    let dealt_seats: Vec<u8> = vec![0, 1, 2, 3, 4, 5];

    // Player seeds + commitment bindings (pf:client-seed-commit:v1, as the
    // client ledger records them).
    let mut client_seeds = BTreeMap::new();
    let mut commitments = BTreeMap::new();
    for seat in &dealt_seats {
        let mut seed = [0u8; 32];
        seed[0] = *seat;
        seed[31] = *seat;
        client_seeds.insert(*seat, seed);
        commitments.insert(
            *seat,
            hex::encode(mental_poker::pf2_zjh::seed_commitment(&seed, hand_id, *seat)),
        );
    }

    // The dealt cards the seats actually received (from the final deck order).
    let ctx = pf2_zjh::context(hand_id, &dealt_seats).expect("valid roster");
    let deck = LockedDeck::new(&master_seed, ctx);
    let ids = deck.final_card_ids(&client_seeds);
    let mut cards_by_seat: BTreeMap<u8, [u8; 3]> = BTreeMap::new();
    for seat in &dealt_seats {
        let slots = pf2_zjh::positions(&dealt_seats, *seat).expect("dealt seat");
        let mut hand = [0u8; 3];
        for (h, pos) in hand.iter_mut().zip(slots) {
            *h = card_to_id(id_to_card(ids[pos]).expect("full deck"));
        }
        cards_by_seat.insert(*seat, hand);
    }

    let bundle = assemble_bundle(&master_seed, hand_id, &dealt_seats, &client_seeds, &cards_by_seat, &commitments);
    let verified = pf2_zjh::verify(&bundle).expect("genuine bundle must verify");

    // Proven hands must equal the dealt hands, seat by seat.
    for (seat, cards) in &cards_by_seat {
        let proven = verified.hands.get(seat).expect("proven seat");
        for (p, c) in proven.iter().zip(cards) {
            assert_eq!(*p, Some(*c), "seat {seat} proven card mismatch");
        }
    }
    // Commitments must be reproduced verbatim.
    assert_eq!(verified.commitments, commitments, "commitment echo mismatch");

    // --- Tamper: a seed commitment that does not match pf:client-seed-commit:v1
    let mut bad = bundle.clone();
    let first_seat = dealt_seats[0];
    bad.commitments.insert(first_seat, "00".repeat(32));
    assert!(
        pf2_zjh::verify(&bad).is_err(),
        "bundle with a wrong seed commitment must be rejected"
    );

    // --- Tamper: an opening card flipped at its proven position
    let mut bad = bundle.clone();
    let opening = bad.deck.openings.first_mut().expect("has openings");
    opening.card = (opening.card + 1) % 52;
    assert!(
        pf2_zjh::verify(&bad).is_err(),
        "bundle with a flipped opening card must be rejected"
    );

    // --- Tamper: a player seed replaced after the fact
    let mut bad = bundle.clone();
    bad.deck.client_seeds.insert("0".into(), "11".repeat(32));
    assert!(
        pf2_zjh::verify(&bad).is_err(),
        "bundle with a substituted player seed must be rejected"
    );
}

#[test]
fn zjh_live_bundle() {
    let Ok(bundle_path) = std::env::var("BK_ZJH_BUNDLE") else {
        eprintln!("skipped: BK_ZJH_BUNDLE not set");
        return;
    };
    let raw = std::fs::read_to_string(&bundle_path)
        .unwrap_or_else(|e| panic!("read {bundle_path}: {e}"));
    let bundle: ZjhBundle = serde_json::from_str(&raw).expect("parse zjh bundle");

    let verified = match pf2_zjh::verify(&bundle) {
        Ok(v) => v,
        Err(e) => panic!("LIVE BUNDLE FAILED VERIFICATION: {e:?}"),
    };
    println!("verified hand_id   : {}", verified.hand_id);
    println!("verified commit    : {}", verified.commit);
    println!("verified dealt     : {:?}", verified.dealt_seats);
    println!("verified withheld  : {:?}", verified.withheld_seats);
    for (seat, hand) in &verified.hands {
        let cards: Vec<String> = hand
            .iter()
            .map(|c| c.map(|id| id_to_card(id).expect("card").to_string()).unwrap_or("??".into()))
            .collect();
        println!("seat {seat}          : {}", cards.join(" "));
    }

    // Independent cross-check against the client-observed data, if provided.
    if let Ok(exp_path) = std::env::var("BK_ZJH_EXPECTED") {
        let exp: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(&exp_path).expect("read BK_ZJH_EXPECTED"),
        )
        .expect("parse expected");
        if let Some(id) = exp.get("hand_id").and_then(|v| v.as_str()) {
            assert_eq!(bundle.hand_id.to_string(), id, "hand_id mismatch");
        }
        if let Some(seen) = exp.get("seen").and_then(|v| v.as_object()) {
            for (seat_str, cards) in seen {
                let seat: u8 = seat_str.parse().expect("seat number");
                let got = verified.hands.get(&seat).expect("proven seat");
                let arr = cards.as_array().expect("card array");
                assert_eq!(arr.len(), 3, "zjh hand is 3 cards");
                for (g, c) in got.iter().zip(arr) {
                    let expect = c.as_str().expect("card string");
                    let proven = g
                        .map(|id| id_to_card(id).expect("card").to_string())
                        .expect("card was opened");
                    assert_eq!(proven, expect, "seat {seat} card mismatch vs observation");
                }
            }
            println!("cross-check        : {} observed seats match the proof", seen.len());
        }
    }
}
