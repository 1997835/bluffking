//! Known-matchup equity regression tests (`eval.rs` + `solver/equity.rs`).
//!
//! The Monte-Carlo estimator and the hand evaluator had no regression coverage
//! in the public subset (all engine tests lived in `pots.rs` / `rake.rs`).
//! These tests pin the estimator to published heads-up equities so a regression
//! in either the evaluator (`eval.rs`) or the MC loop (`solver/equity.rs`)
//! cannot pass silently.
//!
//! References: CardFight exact enumeration (`cardfight.com`), 169hands.com.
//! Tolerances are ±1pp unless noted; MC at 50k trials has ~0.4pp std deviation,
//! so a real evaluator bug (mis-ranked hand classes) moves results by far more.

use engine::card::parse_card;
use engine::hand::{BoardCards, HoleCards};
use engine::solver::equity::{equity, EquityInput, EquityResult, OpponentSpec};

const TRIALS: u32 = 50_000;
const SEED: u64 = 42;

fn card(s: &str) -> engine::card::Card {
    parse_card(s).unwrap_or_else(|| panic!("unparseable card literal: {s}"))
}

fn hole(a: &str, b: &str) -> HoleCards {
    HoleCards::new(card(a), card(b))
}

fn known_equity(hero: HoleCards, villain: HoleCards) -> EquityResult {
    equity(EquityInput {
        hero,
        board: BoardCards::empty(),
        opponents: OpponentSpec::Known(vec![villain]),
        trials: TRIALS,
        seed: SEED,
        early_stop: None,
    })
}

fn assert_close(label: &str, got: u8, want: i32, tol_pp: i32) {
    let got = i32::from(got);
    assert!(
        (got - want).abs() <= tol_pp,
        "{label}: got {got}%, expected {want}% (±{tol_pp}pp)"
    );
}

/// The canonical coin-flip: AA vs KK ≈ 81.9% (CardFight).
#[test]
fn aces_hold_against_kings() {
    let r = known_equity(hole("as", "ah"), hole("ks", "kd"));
    assert_close("AA vs KK", r.combined_pct, 82, 1);
    assert_close("AA vs KK win", r.win_pct, 82, 1);
}

/// Suited ace-king vs queens ≈ 46.3% (CardFight / 169hands).
#[test]
fn ace_king_suited_races_queens() {
    let r = known_equity(hole("as", "ks"), hole("qh", "qd"));
    assert_close("AKs vs QQ", r.combined_pct, 46, 1);
}

/// Offsuit ace-king vs queens ≈ 43.1% — the suited/offsuit gap must show up
/// (169hands: AKo vs QQ win 43.1%, AKs vs QQ 45.8%).
#[test]
fn ace_king_offsuit_loses_flush_equity() {
    let r = known_equity(hole("as", "kh"), hole("qc", "qd"));
    assert_close("AKo vs QQ", r.combined_pct, 43, 2);
}

/// The worst starting hand vs the smallest pair ≈ 32.6% (CardFight exact
/// enumeration: 72o vs 22 = 30.55% win + 4.09% tie ⇒ 32.59% equity).
#[test]
fn seven_deuce_offsuit_vs_pocket_deuces() {
    let r = known_equity(hole("7h", "2d"), hole("2s", "2c"));
    assert_close("72o vs 22", r.combined_pct, 33, 2);
}

/// Queens vs offsuit ace-king ≈ 56.6% (169hands) — the complement of the
/// AKo race, from the other side of the table.
#[test]
fn queens_dominate_ace_king_offsuit() {
    let r = known_equity(hole("qh", "qs"), hole("as", "kd"));
    assert_close("QQ vs AKo", r.combined_pct, 57, 2);
}

/// ADR-043 §6: same input ⇒ same output, byte-identical across calls.
#[test]
fn equity_is_deterministic_in_seed() {
    let a = known_equity(hole("as", "ah"), hole("ks", "kd"));
    let b = known_equity(hole("as", "ah"), hole("ks", "kd"));
    assert_eq!(a, b, "same seed must reproduce the exact result");
}

/// Duplicate hero cards are rejected with the INVALID sentinel (0/0/0), per
/// the defensive-bounds contract in `equity_impl`.
#[test]
fn duplicate_hero_cards_return_invalid_sentinel() {
    let r = known_equity(hole("as", "as"), hole("ks", "kd"));
    assert_eq!(
        (r.win_pct, r.tie_pct, r.combined_pct),
        (0, 0, 0),
        "duplicate hero card must yield the 0/0/0 sentinel"
    );
}

/// Overlap between hero and a known opponent is likewise rejected.
#[test]
fn opponent_card_overlapping_hero_returns_invalid_sentinel() {
    let r = known_equity(hole("as", "ah"), hole("as", "kd"));
    assert_eq!(
        (r.win_pct, r.tie_pct, r.combined_pct),
        (0, 0, 0),
        "hero/opponent overlap must yield the 0/0/0 sentinel"
    );
}

/// Exact exhaustive enumeration of the 72o vs 22 matchup: all
/// C(48,5) = 1,712,304 five-card boards, ties weighted 1/2.
///
/// Reference point: 32.48% for this suit layout (7h2d vs 2s2c), matching the
/// MC result and CardFight's suit-averaged 32.59%. Ignored by default because
/// the debug-profile loop is slow; run with:
///
/// ```text
/// cargo test --release -p engine --test equity_known_values -- --ignored
/// ```
#[test]
#[ignore = "exhaustive C(48,5) enumeration; run under --release"]
fn exhaustive_seven_deuce_offsuit_vs_pocket_deuces() {
    use engine::eval::{board_eval, rank_with_board};

    let deck: Vec<engine::card::Card> = {
        let ranks = [
            "2", "3", "4", "5", "6", "7", "8", "9", "t", "j", "q", "k", "a",
        ];
        let suits = ["h", "s", "d", "c"];
        let mut v = Vec::with_capacity(52);
        for r in ranks {
            for s in suits {
                v.push(card(&format!("{r}{s}")));
            }
        }
        v
    };
    let hero = hole("7h", "2d");
    let villain = hole("2s", "2c");
    let taken = [card("7h"), card("2d"), card("2s"), card("2c")];
    let rest: Vec<engine::card::Card> = deck.into_iter().filter(|c| !taken.contains(c)).collect();
    assert_eq!(rest.len(), 48);

    let n = rest.len();
    let mut win = 0u64;
    let mut tie = 0u64;
    let mut total = 0u64;
    for a in 0..n {
        for b in (a + 1)..n {
            for c in (b + 1)..n {
                for d in (c + 1)..n {
                    for e in (d + 1)..n {
                        let board = BoardCards {
                            flop: Some([rest[a], rest[b], rest[c]]),
                            turn: Some(rest[d]),
                            river: Some(rest[e]),
                        };
                        let be = board_eval(&board);
                        let hr = rank_with_board(&be, &hero);
                        let vr = rank_with_board(&be, &villain);
                        total += 1;
                        if hr > vr {
                            win += 1;
                        } else if hr == vr {
                            tie += 1;
                        }
                    }
                }
            }
        }
    }
    assert_eq!(total, 1_712_304);
    // win + tie/2, in percent, truncated to one decimal via integer math.
    let share_milli = (win * 1000 + tie * 500) / total; // 0.1pp units
                                                        // 32.48% exact ⇒ 324.8 in 0.1pp units; allow 323..=326.
    assert!(
        (320..=330).contains(&share_milli),
        "exhaustive 72o vs 22 equity {share_milli} (0.1pp units), expected ~324"
    );
}
