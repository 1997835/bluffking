//! Heads-up turn / river check-or-jam game with an optional exact OOP lead.
//! Both players' flop actions condition the blueprint ranges through the same
//! public likelihood model. The chance node deals every compatible river.
//! Solver allocation, CFR, best-response measurement and traversal run off actor.

use super::{
    preflop_blueprint::{flop_reach, FlopReach},
    strategy::LineEvidence,
    BotPersona, DecisionContext,
};
use engine::{Card, Chips, HoleCards, PlayerAction, Street};
use gto_solver::{
    policy::{PolicyAction, PolicyStep, SolvedPostflop},
    Player, SolveControl, SolveLimits, SolveRequest, SolveStreet,
};
use rand::{rngs::StdRng, Rng};
use std::{sync::LazyLock, time::Instant};

// The global live-solve permit is shared with other bot policies. Limit this
// solver to one CPU even if the process-wide Rayon pool has more threads.
static POOL: LazyLock<Option<rayon::ThreadPool>> = LazyLock::new(|| {
    rayon::ThreadPoolBuilder::new()
        .num_threads(1)
        .thread_name(|_| "shark-turn-cfr".into())
        .build()
        .ok()
});

mod ranges;

pub(crate) struct Request {
    board: [Card; 4],
    seats: [u8; 2], // OOP, IP
    pot: u32,
    stack: u32,
    root_lead: Option<u32>,
    preflop: FlopReach,
    lines: [LineEvidence; 2],
}

pub(crate) struct Query {
    path: Vec<PolicyStep>,
    hero: HoleCards,
    actor: Player,
    street: Street,
    pot: u32,
    behind: [u32; 2],
    committed: [u32; 2],
    board: Vec<Card>,
    to_call: u32,
    jam_to: u32,
    stack_chips: u32,
    min_raise_to: Option<Chips>,
}

impl Query {
    fn engine_action(&self, action: PolicyAction, effective: u32) -> Option<PlayerAction> {
        match action {
            PolicyAction::Check if self.to_call == 0 => Some(PlayerAction::Check),
            PolicyAction::Fold if self.to_call > 0 => Some(PlayerAction::Fold),
            // The engine caps Call at the caller's remaining stack.
            PolicyAction::Call if self.to_call > 0 => Some(PlayerAction::Call),
            PolicyAction::Bet(n) if self.to_call == 0 => {
                let n = u32::try_from(n).ok()?;
                (n >= self.min_raise_to?.0 && n < effective)
                    .then_some(PlayerAction::Raise { amount: Chips(n) })
            }
            PolicyAction::AllIn(n) if u32::try_from(n).ok()? == effective => {
                // At decision nodes with a legal jam, our current commitment is zero.
                // If the opponent has less than a blind, use the smallest legal
                // covering bet (or our own all-in if we cannot make that minimum).
                let wager = effective.max(self.min_raise_to?.0).min(self.stack_chips);
                Some(if wager == self.stack_chips {
                    PlayerAction::AllIn
                } else {
                    PlayerAction::Raise {
                        amount: Chips(wager),
                    }
                })
            }
            _ => None,
        }
    }
}

pub(crate) struct Decision {
    actions: Vec<(PlayerAction, f32)>,
    pub(super) sized: bool,
    iterations: u32,
    // Conservative unilateral improvement bound, including removed joint mass.
    max_gap: f64,
}

impl Decision {
    pub(crate) fn sample(&self, rng: &mut StdRng) -> PlayerAction {
        let mut draw =
            rng.gen::<f64>() * self.actions.iter().map(|(_, p)| f64::from(*p)).sum::<f64>();
        for (action, p) in &self.actions {
            draw -= f64::from(*p);
            if draw < 0.0 {
                return action.clone();
            }
        }
        self.actions
            .last()
            .expect("admitted mixed policy")
            .0
            .clone()
    }
    pub(crate) fn quality(&self) -> (u32, f64) {
        (self.iterations, self.max_gap)
    }
}

impl Request {
    pub(crate) fn from_context(ctx: &DecisionContext<'_>) -> Option<(Self, Query)> {
        (ctx.street == Street::Turn)
            .then(|| Self::new(ctx))
            .flatten()
    }
    /// Only the owner of the hand's turn-policy provenance should call this
    /// after a previously played turn root. No independent river re-root.
    pub(crate) fn after_turn(ctx: &DecisionContext<'_>) -> Option<(Self, Query)> {
        (ctx.street == Street::River)
            .then(|| Self::new(ctx))
            .flatten()
    }

    fn new(ctx: &DecisionContext<'_>) -> Option<(Self, Query)> {
        Self::from_root(ctx, false)
    }

    pub(super) fn sized_turn(ctx: &DecisionContext<'_>) -> Option<(Self, Query)> {
        Self::from_root(ctx, true)
    }

    fn from_root(ctx: &DecisionContext<'_>, include_lead: bool) -> Option<(Self, Query)> {
        let table = ctx.table;
        if ctx.persona != BotPersona::Shark
            || !ctx.plain_cash
            || ctx.has_straddle
            || table.seats.len() != 2
        {
            return None;
        }
        let dealer = table.dealer_seat;
        let oop = table.seats.iter().find(|p| p.seat != dealer)?;
        let ip = table.seats.iter().find(|p| p.seat == dealer)?;
        if oop.folded || ip.folded {
            return None;
        }
        let seats = [oop.seat, ip.seat];
        let history = ctx.public_history?;
        let after = &history
            [history.partition_point(|f| matches!(f.street, Street::Preflop | Street::Flop))..];
        let turn = &after[..after.partition_point(|f| f.street == Street::Turn)];
        let opening = turn
            .first()
            .filter(|f| f.seat == oop.seat && f.increased_bet && f.to_call_before == 0);
        // A new river betting round can follow exactly two checks or the
        // OOP lead and its closing call, with both starting pots reconstructed.
        let prior_call = if ctx.street == Street::River {
            match turn {
                [a, b] if a.action == PlayerAction::Check && b.action == PlayerAction::Check => 0,
                [a, b]
                    if include_lead
                        && opening.is_some()
                        && b.seat == ip.seat
                        && b.is_call_like()
                        && b.amount == a.amount =>
                {
                    a.amount
                }
                _ => return None,
            }
        } else {
            0
        };
        let paid = [oop.committed_this_street, ip.committed_this_street];
        let jam_to = oop
            .stack
            .checked_add(paid[0])?
            .min(ip.stack.checked_add(paid[1])?);
        let stack = jam_to.checked_add(prior_call)?;
        let turn_pot = ctx
            .pot
            .0
            .checked_sub(paid[0])?
            .checked_sub(paid[1])?
            .checked_sub(prior_call.checked_mul(2)?)?;
        if stack == 0 || turn_pot < ctx.big_blind {
            return None;
        }
        let root_lead = if include_lead {
            let standard = turn_pot.div_ceil(2).max(ctx.big_blind);
            let n = opening.map_or(standard, |f| f.committed_to);
            // The standard lead is available from the root. An actual different
            // OOP size can expand the menu for IP before IP takes its first
            // action, and the same expansion follows IP's call onto the river.
            if n >= stack
                || (n != standard && ctx.seat != ip.seat)
                || (opening.is_none() && stack <= turn_pot / 2)
            {
                return None;
            }
            Some(n)
        } else {
            if stack > turn_pot / 2 {
                return None;
            }
            None
        };
        i32::try_from(turn_pot).ok()?;
        i32::try_from(stack).ok()?;
        let mut path = Vec::new();
        let mut previous = Street::Turn;
        for fact in after {
            if fact.street != previous {
                if previous != Street::Turn || fact.street != Street::River {
                    return None;
                }
                path.push(PolicyStep::Deal(ctx.board.river?));
                previous = fact.street;
            }
            let idx = seats.iter().position(|&s| s == fact.seat)?;
            let action = match fact.action {
                PlayerAction::Check => PolicyAction::Check,
                _ if fact.street == Street::Turn
                    && root_lead.is_some()
                    && fact.increased_bet
                    && Some(fact.committed_to) == root_lead =>
                {
                    PolicyAction::Bet(i32::try_from(fact.committed_to).ok()?)
                }
                _ if fact.street == Street::Turn && root_lead.is_some() && fact.is_call_like() => {
                    PolicyAction::Call
                }
                // Uncallable excess at a HU jam has identical fold/call payoffs.
                PlayerAction::Raise { .. } | PlayerAction::AllIn
                    if fact.increased_bet
                        && (fact.to_call_before == 0 || root_lead.is_some())
                        && fact.committed_to >= jam_to =>
                {
                    PolicyAction::AllIn(i32::try_from(jam_to).ok()?)
                }
                _ => return None,
            };
            path.push(PolicyStep::Act {
                player: [Player::Oop, Player::Ip][idx],
                action,
            });
        }
        if ctx.street == Street::River && previous == Street::Turn {
            path.push(PolicyStep::Deal(ctx.board.river?));
        }
        let actor = seats.iter().position(|&s| s == ctx.seat)?;
        let committed = paid.map(|n| n.min(jam_to));
        if ctx.to_call.0.min(ctx.stack_chips)
            != committed[1 - actor].saturating_sub(committed[actor])
        {
            return None;
        }
        // Reconcile the complete *physical* betting rounds first. Only the
        // quantities passed to the solver are capped at the contestable stack.
        let preflop = flop_reach(ctx)?;
        if preflop.dealer != ip.seat {
            return None;
        }
        let [a, b, c] = ctx.board.flop?;
        let request = Self {
            board: [a, b, c, ctx.board.turn?],
            seats,
            pot: turn_pot,
            stack,
            root_lead,
            preflop,
            lines: seats.map(|s| LineEvidence::before_turn(ctx, s)),
        };
        let query = Query {
            path,
            hero: ctx.hole,
            actor: [Player::Oop, Player::Ip][actor],
            street: ctx.street,
            pot: turn_pot
                .checked_add(prior_call.checked_mul(2)?)?
                .checked_add(committed[0])?
                .checked_add(committed[1])?,
            behind: committed.map(|n| jam_to - n),
            jam_to,
            committed,
            board: ctx.board.all_cards(),
            to_call: ctx.to_call.0,
            stack_chips: ctx.stack_chips,
            min_raise_to: ctx.min_raise_to,
        };
        Some((request, query))
    }

    pub(crate) fn solve(self, query: Query, deadline: Instant) -> Option<Decision> {
        if Instant::now() >= deadline {
            return None;
        }
        let (ranges, tail_loss) = ranges::for_solve(&self)?;
        if Instant::now() >= deadline {
            return None;
        }
        let [a, b, c, t] = self.board;
        let [oop_range, ip_range] = ranges;
        let req = SolveRequest {
            street: SolveStreet::Turn,
            flop: [a, b, c],
            turn: Some(t),
            river: None,
            oop_range,
            ip_range,
            starting_pot: self.pot as i32,
            effective_stack: self.stack as i32,
            bet_sizes: "a".into(),
            raise_sizes: if self.root_lead.is_some() {
                "a".into()
            } else {
                String::new()
            },
            hero: None,
            solving_player: Player::Oop,
            limits: SolveLimits {
                max_memory_bytes: 12_000_000,
                max_iterations: 80,
                target_exploitability_pct_of_pot: 0.0075,
            },
        };
        let ctl = SolveControl {
            deadline: Some(deadline),
            cancel: None,
        };
        let lead = self.root_lead.map(|n| n as i32);
        let mut policy = POOL
            .as_ref()?
            .install(|| SolvedPostflop::solve_with_root_lead(req, &ctl, lead))
            .ok()?;
        let quality = policy.root_quality();
        // The solver measures on a fixed cadence and once more at a time
        // cutoff. Only accept the first regularly scheduled converged check.
        // With the fixed one-thread pool, later queries reproduce that same
        // strategy even when they start with a different remaining budget.
        let cadence = if self.root_lead.is_some() {
            gto_solver::ROOT_LEAD_CADENCE
        } else {
            10
        };
        if !quality.iterations.is_multiple_of(cadence) || Instant::now() >= deadline {
            return None;
        }
        let decision = POOL
            .as_ref()?
            .install(|| policy.decision(&query.path, query.hero))
            .ok()?;
        if decision.street != query.street
            || decision.player != query.actor
            || decision.pot != i32::try_from(query.pot).ok()?
            || decision.remaining_stacks != query.behind.map(|v| v as i32)
            || decision.committed_this_street != query.committed.map(|v| v as i32)
            || decision.board.get(3..) != query.board.get(3..)
            || decision.board.len() != query.board.len()
            || !decision.board[..3]
                .iter()
                .all(|c| query.board[..3].contains(c))
        {
            return None;
        }
        let mut actions = Vec::new();
        for f in decision.actions {
            let action = query.engine_action(f.action, query.jam_to)?;
            if f.probability > 0.0 {
                actions.push((action, f.probability));
            }
        }
        if actions.is_empty() || Instant::now() >= deadline {
            return None;
        }
        Some(Decision {
            sized: self.root_lead.is_some(),
            actions,
            iterations: quality.iterations,
            max_gap: 2.0 * f64::from(quality.exploitability_fraction_of_pot) + tail_loss,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bot::preflop_blueprint::snapshot_with;
    use engine::{GameHand, PlayerId, PokerRng};
    use rand::SeedableRng;
    use std::time::Duration;

    fn act(h: &mut GameHand, p: PlayerAction) {
        h.apply_action(h.snapshot().current_actor.unwrap(), p)
            .unwrap();
    }
    fn raised_hand(seed: u8) -> GameHand {
        turn_hand(seed, 1000, 1000, 595)
    }

    fn turn_hand(seed: u8, oop: u32, ip: u32, flop_bet: u32) -> GameHand {
        let mut h = GameHand::new_with_rng(
            vec![(PlayerId(34), Chips(ip), 2), (PlayerId(71), Chips(oop), 7)],
            0,
            Chips(10),
            Chips(5),
            PokerRng::from_seed_bytes([seed; 32]),
        );
        h.start().unwrap();
        for amount in [25, 75, 150, 300] {
            act(
                &mut h,
                PlayerAction::Raise {
                    amount: Chips(amount),
                },
            );
        }
        act(&mut h, PlayerAction::Call);
        act(
            &mut h,
            PlayerAction::Raise {
                amount: Chips(flop_bet),
            },
        );
        act(&mut h, PlayerAction::Call);
        h
    }

    fn query(hand: &GameHand) -> (Request, Query) {
        snapshot_with(hand, |_| {}, |ctx| Request::new(ctx)).unwrap()
    }

    #[test]
    fn unequal_stack_jams_and_calls_match_real_engine_chips() {
        let raise = |n| PlayerAction::Raise { amount: Chips(n) };
        for (oop, ip, flop_bet, expected_jam) in [
            (1000, 1500, 595, PlayerAction::AllIn), // shorter bettor
            (1500, 1000, 595, raise(105)),          // covering bettor
            (1500, 1000, 695, raise(10)),           // opponent has just 5
            (1002, 1000, 695, PlayerAction::AllIn), // both below the BB
            (1000, 1500, 695, PlayerAction::AllIn), // legal short opening all-in
        ] {
            let mut hand = turn_hand(18, oop, ip, flop_bet);
            let (root, q) = query(&hand);
            let effective = oop.min(ip) - 300 - flop_bet;
            assert_eq!(root.stack, effective);
            assert_eq!(q.behind, [effective; 2]);
            let jam = PolicyAction::AllIn(effective as i32);
            let action = q.engine_action(jam, effective).unwrap();
            assert_eq!(action, expected_jam);
            act(&mut hand, action);
            let (reply, q) = query(&hand);
            assert_eq!(
                q.path,
                [PolicyStep::Act {
                    player: Player::Oop,
                    action: jam
                }]
            );
            assert_eq!((reply.pot, q.pot), (root.pot, root.pot + effective));
            assert_eq!(q.behind, [0, effective]);
            assert_eq!(q.committed, [effective, 0]);
            assert_eq!(
                q.engine_action(PolicyAction::Call, effective),
                Some(PlayerAction::Call)
            );
            act(&mut hand, PlayerAction::Call);
            assert!(hand.is_done());
        }
    }

    #[test]
    fn covering_overage_has_identical_payoffs_and_a_smaller_wager_stays_off_tree() {
        let raise = |n| PlayerAction::Raise { amount: Chips(n) };
        let root = turn_hand(18, 1500, 1000, 595);
        for reply in [PlayerAction::Call, PlayerAction::Fold] {
            let settle = |open| {
                let mut hand = root.clone();
                act(&mut hand, open);
                let (_, q) = query(&hand);
                assert_eq!(q.pot, 1895);
                assert_eq!(q.committed, [105, 0]);
                act(&mut hand, reply.clone());
                hand.finish().final_stacks
            };
            assert_eq!(settle(raise(105)), settle(raise(106)));
            assert_eq!(settle(raise(105)), settle(PlayerAction::AllIn));
        }
        let mut hand = root;
        act(&mut hand, raise(104));
        assert!(snapshot_with(&hand, |_| {}, |ctx| Request::from_context(ctx)).is_none());
        act(&mut hand, PlayerAction::Call);
        assert!(snapshot_with(&hand, |_| {}, |ctx| Request::after_turn(ctx)).is_none());
    }

    #[test]
    fn public_overjam_response_uses_turn_policy_through_normal_strategy() {
        let mut hand = turn_hand(18, 1000, 1500, 595);
        act(&mut hand, PlayerAction::Check);
        act(&mut hand, PlayerAction::AllIn);
        snapshot_with(
            &hand,
            |_| {},
            |ctx| {
                let (request, query) = Request::from_context(ctx).unwrap();
                assert_eq!(query.to_call, 605);
                assert_eq!(query.pot, 1895);
                let decision = request
                    .solve(query, Instant::now() + Duration::from_secs(8))
                    .unwrap();
                let policy = crate::bot::postflop_work::Policy::Turn(decision, Street::Turn);
                let (action, _, source) =
                    crate::bot::table_decision_with_postflop(ctx, None, Some(policy));
                assert_eq!(source, "hu_turn_jam_model");
                assert!(matches!(action, PlayerAction::Fold | PlayerAction::Call));
                assert!(hand
                    .validate_action(hand.snapshot().current_actor.unwrap(), &action)
                    .is_ok());
            },
        );
    }

    #[test]
    #[ignore = "explicit exact-tree capacity measurement on a real single-raised HU flop"]
    fn measure_single_raised_flop_tree() {
        use std::fmt::Write;
        let mut h = GameHand::new_with_rng(
            vec![(PlayerId(1), Chips(1000), 2), (PlayerId(2), Chips(1000), 7)],
            0,
            Chips(10),
            Chips(5),
            PokerRng::from_seed_bytes([42; 32]),
        );
        h.start().unwrap();
        act(&mut h, PlayerAction::Raise { amount: Chips(25) });
        act(&mut h, PlayerAction::Call);
        snapshot_with(
            &h,
            |_| {},
            |ctx| {
                let reach = flop_reach(ctx).unwrap();
                let cards: Vec<_> = engine::Rank::ALL
                    .into_iter()
                    .flat_map(|r| engine::Suit::ALL.map(|s| Card::new(r, s)))
                    .collect();
                let seats = [ctx.bb_seat, ctx.sb_seat];
                let mut ranges = [String::new(), String::new()];
                for (i, &a) in cards.iter().enumerate() {
                    for &b in &cards[i + 1..] {
                        if ctx.board.all_cards().contains(&a) || ctx.board.all_cards().contains(&b)
                        {
                            continue;
                        }
                        let h = HoleCards::new(b, a);
                        for (range, seat) in ranges.iter_mut().zip(seats) {
                            let w = reach.weight(seat, h).unwrap();
                            if w > 0. {
                                if !range.is_empty() {
                                    range.push(',');
                                }
                                write!(range, "{b}{a}:{w}").unwrap();
                            }
                        }
                    }
                }
                for size in ["a", "50%"] {
                    let req = SolveRequest {
                        street: SolveStreet::Flop,
                        flop: ctx.board.flop.unwrap(),
                        turn: None,
                        river: None,
                        oop_range: ranges[0].clone(),
                        ip_range: ranges[1].clone(),
                        starting_pot: 50,
                        effective_stack: 975,
                        bet_sizes: size.into(),
                        raise_sizes: String::new(),
                        hero: None,
                        solving_player: Player::Oop,
                        limits: SolveLimits {
                            max_memory_bytes: 12_000_000,
                            max_iterations: 80,
                            target_exploitability_pct_of_pot: 0.0075,
                        },
                    };
                    let now = Instant::now();
                    let result = POOL.as_ref().unwrap().install(|| {
                        SolvedPostflop::solve(
                            req,
                            &SolveControl {
                                deadline: Some(now + Duration::from_millis(400)),
                                cancel: None,
                            },
                        )
                        .map(|p| p.root_quality())
                    });
                    assert!(
                        matches!(result, Err(gto_solver::policy::PolicyError::Solve(gto_solver::SolveError::TooLarge {estimated, cap})) if estimated > cap)
                    );
                    eprintln!(
                        "HU flop {:?} live combos {:?}, open {size}: {result:?}, elapsed {:?}",
                        ctx.board.flop,
                        ranges.each_ref().map(|r| r.split(',').count()),
                        now.elapsed()
                    );
                }
            },
        );
    }

    #[tokio::test]
    async fn exact_turn_lead_uses_expanded_solver_and_reaches_its_river() {
        let _guard = crate::bot::postflop_work::TEST_WORKER.lock().await;
        use crate::bot::{
            postflop_work::{Hand, Pending, Policy},
            table_decision_with_postflop,
        };
        let mut hand = turn_hand(36, 1500, 1000, 595);
        act(&mut hand, PlayerAction::Raise { amount: Chips(37) });
        let mut work = Hand::default();
        for street in [Street::Turn, Street::River] {
            let pending = snapshot_with(&hand, |_| {}, |ctx| work.prepare(ctx, None)).unwrap();
            let Pending::Turn(rx, _) = pending else {
                panic!("expected expanded CFR tree")
            };
            let d = rx.await.unwrap().expect("converged live policy");
            assert!(d.sized && d.quality().1 <= 0.02);
            if street == Street::Turn {
                assert!(d
                    .actions
                    .iter()
                    .any(|(a, p)| a == &PlayerAction::Call && *p > 0.));
            }
            let (seat, action, source) = snapshot_with(
                &hand,
                |_| {},
                |ctx| {
                    let (a, _, s) =
                        table_decision_with_postflop(ctx, None, Some(Policy::Turn(d, street)));
                    (ctx.seat, a, s)
                },
            );
            assert_eq!(
                source,
                if street == Street::Turn {
                    "hu_turn_sized_model"
                } else {
                    "hu_turn_sized_river"
                }
            );
            assert!(hand
                .validate_action(hand.snapshot().current_actor.unwrap(), &action)
                .is_ok());
            if street == Street::Turn {
                work.record(seat, street, source);
                act(&mut hand, PlayerAction::Call);
                act(&mut hand, PlayerAction::AllIn);
            }
        }
    }

    #[test]
    fn second_turn_decision_requires_own_model_check() {
        let mut hand = raised_hand(18);
        act(&mut hand, PlayerAction::Check);
        act(&mut hand, PlayerAction::AllIn);
        snapshot_with(
            &hand,
            |_| {},
            |ctx| {
                let mut work = crate::bot::postflop_work::Hand::default();
                work.record(ctx.seat, Street::Turn, "range_policy");
                assert!(Request::from_context(ctx).is_some());
                assert!(!work.admits_turn(ctx));
                assert!(crate::bot::terminal_range::Request::from_context(ctx).is_some());
                work.record(ctx.seat, Street::Turn, "hu_turn_jam_model");
                assert!(work.admits_turn(ctx));
            },
        );
    }

    #[test]
    fn turn_model_chance_policy_matches_real_turn_and_river_after_checks() {
        verify_chance_path(Duration::from_secs(8));
    }

    #[test]
    #[ignore = "explicit live worker deadline measurement"]
    fn turn_model_worker_budget() {
        verify_chance_path(Duration::from_millis(400));
    }

    fn verify_chance_path(budget: Duration) {
        let mut h = turn_hand(18, 1500, 1000, 595);
        let choose = |h: &GameHand, river: bool| {
            snapshot_with(
                h,
                |_| {},
                |ctx| {
                    let (r, q) = if river {
                        Request::after_turn(ctx)
                    } else {
                        Request::from_context(ctx)
                    }
                    .unwrap();
                    let root = r.pot;
                    let begin = Instant::now();
                    let range = ranges::for_solve(&r).expect("concentrated public ranges");
                    eprintln!(
                        "turn sparse tail {:0.6} preparation {:?} combos {:?}",
                        range.1,
                        begin.elapsed(),
                        range.0.each_ref().map(|s| s.split(',').count())
                    );
                    let start = Instant::now();
                    let out = r.solve(q, start + budget).unwrap();
                    eprintln!(
                        "turn solved {:?} {:?} ({} pot), river={river}",
                        out.quality(),
                        start.elapsed(),
                        root
                    );
                    assert!(out.quality().1 <= 0.02);
                    let mut rng = StdRng::seed_from_u64(17);
                    let action = out.sample(&mut rng);
                    let jam = PlayerAction::Raise { amount: Chips(105) };
                    assert!(action == PlayerAction::Check || action == jam);
                    assert!(h
                        .validate_action(h.snapshot().current_actor.unwrap(), &action)
                        .is_ok());
                },
            )
        };
        choose(&h, false);
        act(&mut h, PlayerAction::Check);
        act(&mut h, PlayerAction::Check);
        choose(&h, true);
    }
}
