//! State-machine model test of the callback/dispatcher layer: random op
//! sequences run against a reference model and the real DB/dispatcher
//! functions, comparing full agent/callback/inbox state after every step.
//! `PROPTEST_CASES` tunes depth (default kept small for PR CI).

use std::collections::{BTreeMap, BTreeSet};

use proptest::prelude::*;
use saturn::callback_answer::{answer_callback, AnswerCtx, AnswerError, Delivered};
use saturn::config::WorkspaceConfig;
use saturn::db::{self, MessageSender, MessageType, SqlitePool, Urgency};
use saturn::dispatcher::{
    available_dispatch_slots, claim_dispatch_turn, ping::build_ping_payload, select_dispatch_batch,
};
use saturn::events::EventBus;
use saturn::skills::sync_wait;

use crate::common::{create_test_agent, empty_interrupt_map, exec, scalar, test_pool};

const AGENTS: usize = 3;
const USER: &str = "system";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum From {
    User,
    Agent(usize),
}

#[derive(Clone, Debug)]
enum Op {
    Send { from: From, to: usize, urgent: bool },
    Ask { from: usize, to: usize },
    Fulfill { cb: usize, wrong_responder: bool },
    RacingFulfill { cb: usize },
    AbortedClaim { cb: usize },
    Reopen { cb: usize },
    Terminate { agent: usize },
    Ping { throttled: bool },
    Defer { cb: usize, clear: bool },
    SetPaused(bool),
    SetCap(usize),
    Tick,
    ForceClaim { agent: usize },
    FinishTurn { agent: usize },
}

fn op_strategy() -> impl Strategy<Value = Op> {
    let agent = 0..AGENTS;
    let from = prop_oneof![Just(From::User), (0..AGENTS).prop_map(From::Agent)];
    let cb = 0..16usize;
    prop_oneof![
        4 => (from, agent.clone(), any::<bool>())
            .prop_map(|(from, to, urgent)| Op::Send { from, to, urgent }),
        4 => (agent.clone(), agent.clone()).prop_map(|(from, to)| Op::Ask { from, to }),
        3 => (cb.clone(), any::<bool>())
            .prop_map(|(cb, wrong_responder)| Op::Fulfill { cb, wrong_responder }),
        1 => cb.clone().prop_map(|cb| Op::RacingFulfill { cb }),
        1 => cb.clone().prop_map(|cb| Op::AbortedClaim { cb }),
        1 => cb.clone().prop_map(|cb| Op::Reopen { cb }),
        1 => agent.clone().prop_map(|agent| Op::Terminate { agent }),
        2 => any::<bool>().prop_map(|throttled| Op::Ping { throttled }),
        2 => (cb, any::<bool>()).prop_map(|(cb, clear)| Op::Defer { cb, clear }),
        1 => any::<bool>().prop_map(Op::SetPaused),
        1 => (1..=AGENTS).prop_map(Op::SetCap),
        6 => Just(Op::Tick),
        1 => agent.clone().prop_map(|agent| Op::ForceClaim { agent }),
        4 => agent.prop_map(|agent| Op::FinishTurn { agent }),
    ]
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Status {
    Idle,
    Executing,
    Terminated,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CbStatus {
    Pending,
    Fulfilled,
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Std { from: From, urgent: bool },
    Request(usize),
    Response(usize),
    Failed(usize),
    Reminder(usize),
}

impl Kind {
    fn msg_type(self) -> &'static str {
        match self {
            Kind::Std { .. } => "standard",
            Kind::Request(_) => "callback_request",
            Kind::Response(_) => "callback_response",
            Kind::Failed(_) => "callback_failed",
            Kind::Reminder(_) => "system",
        }
    }

    fn callback(self) -> Option<usize> {
        match self {
            Kind::Std { .. } => None,
            Kind::Request(c) | Kind::Response(c) | Kind::Failed(c) | Kind::Reminder(c) => Some(c),
        }
    }

    /// Dequeue order key: priority first, then message-class rank.
    fn rank(self) -> (u8, u8) {
        let urgency = matches!(self, Kind::Std { urgent: true, .. }) as u8;
        let class = match self {
            Kind::Response(_) => 1,
            Kind::Failed(_) => 2,
            Kind::Request(_) => 3,
            Kind::Reminder(_) => 4,
            Kind::Std { .. } => 5,
        };
        (1 - urgency, class)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MsgState {
    Queued,
    InFlight,
    Processed,
    Deleted,
}

#[derive(Clone, Debug)]
struct Msg {
    id: String,
    to: usize,
    kind: Kind,
    state: MsgState,
}

impl Msg {
    fn unprocessed(&self) -> bool {
        matches!(self.state, MsgState::Queued | MsgState::InFlight)
    }
}

#[derive(Clone, Debug)]
struct Cb {
    id: String,
    asker: usize,
    responder: usize,
    status: CbStatus,
    pinged: bool,
    deferred: bool,
}

#[derive(Clone, Debug)]
struct AgentM {
    status: Status,
    turn_open: bool,
}

struct Model {
    agents: Vec<AgentM>,
    cbs: Vec<Cb>,
    msgs: Vec<Msg>,
    paused: bool,
    cap: usize,
}

impl Model {
    fn queued(&self, agent: usize) -> impl Iterator<Item = (usize, &Msg)> {
        self.msgs
            .iter()
            .enumerate()
            .filter(move |(_, m)| m.to == agent && m.state == MsgState::Queued)
    }

    fn has_outbound_pending(&self, agent: usize) -> bool {
        self.cbs
            .iter()
            .any(|c| c.asker == agent && c.status == CbStatus::Pending)
    }

    fn retract_reminders(&mut self, cb: usize) {
        for m in &mut self.msgs {
            if m.kind == Kind::Reminder(cb) && m.unprocessed() {
                m.state = MsgState::Deleted;
            }
        }
    }

    fn ready(&self) -> BTreeSet<usize> {
        (0..AGENTS)
            .filter(|&a| self.agents[a].status == Status::Idle && self.queued(a).next().is_some())
            .collect()
    }

    fn prune_stale_reminders(&mut self, agent: usize) {
        let outbound = self.has_outbound_pending(agent);
        let traffic = self
            .queued(agent)
            .any(|(_, m)| !matches!(m.kind, Kind::Reminder(_)));
        for i in 0..self.msgs.len() {
            let m = &self.msgs[i];
            let Kind::Reminder(c) = m.kind else { continue };
            if m.to != agent || m.state != MsgState::Queued {
                continue;
            }
            let cb = &self.cbs[c];
            let live = cb.status == CbStatus::Pending && cb.responder == agent && !cb.deferred;
            if !live || outbound || traffic {
                self.msgs[i].state = MsgState::Deleted;
            }
        }
    }

    /// Heads the real dequeue may pick (FIFO ties within a second are
    /// unordered), and the batch each head implies.
    fn claim_options(&self, agent: usize) -> Vec<(usize, BTreeSet<usize>)> {
        let Some(best) = self.queued(agent).map(|(_, m)| m.kind.rank()).min() else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for (head, m) in self.queued(agent).filter(|(_, m)| m.kind.rank() == best) {
            let batch: BTreeSet<usize> = match m.kind {
                Kind::Std {
                    from: From::User,
                    urgent: false,
                } => self
                    .queued(agent)
                    .filter(|(_, o)| o.kind == m.kind)
                    .map(|(i, _)| i)
                    .collect(),
                Kind::Std {
                    from: From::Agent(_),
                    urgent: true,
                } => self
                    .queued(agent)
                    .filter(|(_, o)| o.kind == m.kind)
                    .map(|(i, _)| i)
                    .collect(),
                _ => [head].into(),
            };
            out.push((head, batch));
        }
        out
    }

    fn ping_eligible(&self, agent: usize, throttled: bool) -> BTreeSet<usize> {
        let a = &self.agents[agent];
        if a.status != Status::Idle
            || self.has_outbound_pending(agent)
            || self.msgs.iter().any(|m| m.to == agent && m.unprocessed())
        {
            return BTreeSet::new();
        }
        (0..self.cbs.len())
            .filter(|&c| {
                let cb = &self.cbs[c];
                cb.responder == agent
                    && cb.status == CbStatus::Pending
                    && !cb.deferred
                    && !(throttled && cb.pinged)
            })
            .collect()
    }
}

struct Real {
    pool: SqlitePool,
    events: EventBus,
    workspace: WorkspaceConfig,
    interrupt_map: saturn::InterruptMap,
    sync_parked: sync_wait::SyncParked,
    agent_ids: Vec<String>,
}

impl Real {
    fn ctx(&self) -> AnswerCtx<'_> {
        AnswerCtx {
            pool: &self.pool,
            events: &self.events,
            workspace: &self.workspace,
            interrupt_map: &self.interrupt_map,
            sync_parked: &self.sync_parked,
        }
    }

    fn agent_index(&self, id: &str) -> usize {
        self.agent_ids
            .iter()
            .position(|a| a == id)
            .unwrap_or_else(|| panic!("unknown agent {id}"))
    }
}

struct Harness {
    model: Model,
    real: Real,
    turns: BTreeMap<usize, Vec<String>>,
}

impl Harness {
    async fn new() -> Self {
        let pool = test_pool().await;
        let mut agent_ids = Vec::new();
        for i in 0..AGENTS {
            agent_ids.push(create_test_agent(&pool, &format!("a{i}"), None).await.id);
        }
        let (events, _) = EventBus::channel(1024);
        let workspace = WorkspaceConfig {
            enabled: false,
            ..WorkspaceConfig::default()
        };
        Harness {
            model: Model {
                agents: vec![
                    AgentM {
                        status: Status::Idle,
                        turn_open: false,
                    };
                    AGENTS
                ],
                cbs: Vec::new(),
                msgs: Vec::new(),
                paused: false,
                cap: AGENTS,
            },
            real: Real {
                pool,
                events,
                workspace,
                interrupt_map: empty_interrupt_map(),
                sync_parked: sync_wait::new_parked(),
                agent_ids,
            },
            turns: BTreeMap::new(),
        }
    }

    fn pick_cb(&self, cb: usize) -> Option<usize> {
        (!self.model.cbs.is_empty()).then(|| cb % self.model.cbs.len())
    }

    fn push_msg(&mut self, id: String, to: usize, kind: Kind) {
        self.model.msgs.push(Msg {
            id,
            to,
            kind,
            state: MsgState::Queued,
        });
    }

    async fn apply(&mut self, op: &Op) {
        match *op {
            Op::Send { from, to, urgent } => self.send(from, to, urgent).await,
            Op::Ask { from, to } => self.ask(from, to).await,
            Op::Fulfill {
                cb,
                wrong_responder,
            } => {
                if let Some(c) = self.pick_cb(cb) {
                    self.fulfill(c, wrong_responder).await;
                }
            }
            Op::RacingFulfill { cb } => {
                if let Some(c) = self.pick_cb(cb) {
                    self.racing_fulfill(c).await;
                }
            }
            Op::AbortedClaim { cb } => {
                if let Some(c) = self.pick_cb(cb) {
                    self.aborted_claim(c).await;
                }
            }
            Op::Reopen { cb } => {
                if let Some(c) = self.pick_cb(cb) {
                    // Reopen is only sound before a response exists.
                    if self.model.cbs[c].status != CbStatus::Fulfilled {
                        let reopened = db::reopen_callback(&self.real.pool, &self.model.cbs[c].id)
                            .await
                            .unwrap();
                        assert!(!reopened, "reopen must not resurrect pending/failed");
                    }
                }
            }
            Op::Terminate { agent } => self.terminate(agent).await,
            Op::Ping { throttled } => {
                if !self.model.paused {
                    self.ping(throttled).await;
                }
            }
            Op::Defer { cb, clear } => {
                if let Some(c) = self.pick_cb(cb) {
                    self.defer(c, clear).await;
                }
            }
            Op::SetPaused(p) => self.model.paused = p,
            Op::SetCap(cap) => self.model.cap = cap,
            Op::Tick => {
                if !self.model.paused {
                    self.tick().await;
                }
            }
            Op::ForceClaim { agent } => {
                if self.model.agents[agent].status != Status::Idle {
                    let claim = claim_dispatch_turn(
                        &self.real.pool,
                        &self.real.interrupt_map,
                        &self.real.agent_ids[agent],
                    )
                    .await
                    .unwrap();
                    assert!(claim.is_none(), "non-idle agent {agent} was woken");
                }
            }
            Op::FinishTurn { agent } => self.finish_turn(agent).await,
        }
    }

    async fn send(&mut self, from: From, to: usize, urgent: bool) {
        let (sender, urgent) = match from {
            From::User => (MessageSender::User(USER.into()), false),
            From::Agent(a) => {
                if a == to || self.model.agents[a].status == Status::Terminated {
                    return;
                }
                (MessageSender::Agent(self.real.agent_ids[a].clone()), urgent)
            }
        };
        let urgency = if urgent {
            Urgency::Priority
        } else {
            Urgency::Normal
        };
        let sent = db::create_message_if_recipient_active(
            &self.real.pool,
            &sender,
            &self.real.agent_ids[to],
            MessageType::Standard,
            urgency,
            None,
            "m",
            None,
            None,
        )
        .await
        .unwrap();
        let active = self.model.agents[to].status != Status::Terminated;
        assert_eq!(sent.is_some(), active, "send to agent {to}");
        if let Some(m) = sent {
            self.push_msg(m.id, to, Kind::Std { from, urgent });
        }
    }

    async fn ask(&mut self, from: usize, to: usize) {
        if from == to || self.model.agents[from].status == Status::Terminated {
            return;
        }
        let result = db::create_callback_request_message(
            &self.real.pool,
            &MessageSender::Agent(self.real.agent_ids[from].clone()),
            &self.real.agent_ids[to],
            60,
            None,
            Urgency::Normal,
            "q",
            None,
        )
        .await;
        let active = self.model.agents[to].status != Status::Terminated;
        assert_eq!(result.is_ok(), active, "ask {from}->{to}: {result:?}");
        if let Ok((cb, msg)) = result {
            let c = self.model.cbs.len();
            self.model.cbs.push(Cb {
                id: cb.id,
                asker: from,
                responder: to,
                status: CbStatus::Pending,
                pinged: false,
                deferred: false,
            });
            self.push_msg(msg.id, to, Kind::Request(c));
        }
    }

    /// Applies a successful answer's model effects.
    fn model_fulfilled(&mut self, c: usize, delivered: Delivered) {
        let cb = &mut self.model.cbs[c];
        assert_eq!(cb.status, CbStatus::Pending, "second fulfillment of cb {c}");
        cb.status = CbStatus::Fulfilled;
        let asker = cb.asker;
        self.model.retract_reminders(c);
        let asker_alive = self.model.agents[asker].status != Status::Terminated;
        match delivered {
            Delivered::Inbox { message_id } if asker_alive => {
                self.push_msg(message_id, asker, Kind::Response(c))
            }
            Delivered::RecipientGone { .. } if !asker_alive => {}
            other => panic!("cb {c}: unexpected delivery {:?}", delivered_name(&other)),
        }
    }

    async fn fulfill(&mut self, c: usize, wrong_responder: bool) {
        let cb = self.model.cbs[c].clone();
        let responder = if wrong_responder {
            (cb.responder + 1) % AGENTS
        } else {
            cb.responder
        };
        let result = answer_callback(
            &self.real.ctx(),
            &self.real.agent_ids[responder],
            &cb.id,
            "a",
            None,
            None,
        )
        .await;
        match result {
            Ok(delivered) => {
                assert!(!wrong_responder, "non-responder fulfilled cb {c}");
                self.model_fulfilled(c, delivered);
            }
            Err(AnswerError::NotResponsible) => assert!(wrong_responder),
            Err(AnswerError::AlreadyResolved(_)) => {
                assert!(!wrong_responder);
                assert_ne!(cb.status, CbStatus::Pending, "pending cb {c} rejected");
            }
            Err(e) => panic!("fulfill cb {c}: {e}"),
        }
    }

    async fn racing_fulfill(&mut self, c: usize) {
        let cb = self.model.cbs[c].clone();
        let responder = &self.real.agent_ids[cb.responder];
        let ctx = self.real.ctx();
        let (a, b) = tokio::join!(
            answer_callback(&ctx, responder, &cb.id, "a", None, None),
            answer_callback(&ctx, responder, &cb.id, "b", None, None),
        );
        let mut wins = Vec::new();
        for r in [a, b] {
            match r {
                Ok(d) => wins.push(d),
                Err(AnswerError::AlreadyResolved(_)) => {}
                Err(e) => panic!("racing fulfill cb {c}: {e}"),
            }
        }
        let expected = usize::from(cb.status == CbStatus::Pending);
        assert_eq!(wins.len(), expected, "racing fulfill winners for cb {c}");
        if let Some(d) = wins.pop() {
            self.model_fulfilled(c, d);
        }
    }

    async fn aborted_claim(&mut self, c: usize) {
        let id = self.model.cbs[c].id.clone();
        let claimed = db::fulfill_callback(&self.real.pool, &id).await.unwrap();
        let pending = self.model.cbs[c].status == CbStatus::Pending;
        assert_eq!(claimed, pending, "CAS claim of cb {c}");
        if claimed {
            assert!(db::reopen_callback(&self.real.pool, &id).await.unwrap());
            self.model.retract_reminders(c);
        }
    }

    async fn terminate(&mut self, agent: usize) {
        let outcome = saturn::lifecycle::terminate(
            &self.real.pool,
            &self.real.events,
            &self.real.workspace,
            &self.real.interrupt_map,
            &self.real.agent_ids[agent],
            "forced",
        )
        .await
        .unwrap();
        let was_alive = self.model.agents[agent].status != Status::Terminated;
        assert_eq!(outcome.transitioned, was_alive, "terminate {agent}");
        self.model.agents[agent].status = Status::Terminated;
        let mut notices = Vec::new();
        for (c, cb) in self.model.cbs.iter_mut().enumerate() {
            if cb.status != CbStatus::Pending {
                continue;
            }
            let notify = if cb.responder == agent {
                cb.asker
            } else if cb.asker == agent {
                cb.responder
            } else {
                continue;
            };
            cb.status = CbStatus::Failed;
            notices.push((c, notify));
        }
        for (c, notify) in notices {
            self.model.retract_reminders(c);
            let id: String = sqlx::query_scalar(
                "SELECT id FROM messages WHERE msg_type = 'callback_failed' \
                 AND callback_id = ? AND to_agent = ?",
            )
            .bind(&self.model.cbs[c].id)
            .bind(&self.real.agent_ids[notify])
            .fetch_one(&self.real.pool)
            .await
            .unwrap_or_else(|e| panic!("failure notice for cb {c}: {e}"));
            self.push_msg(id, notify, Kind::Failed(c));
        }
    }

    async fn ping(&mut self, throttled: bool) {
        let interval = if throttled { 1_000_000 } else { 0 };
        let listed = db::list_agents_needing_callback_ping(&self.real.pool, interval)
            .await
            .unwrap();
        let listed: BTreeSet<usize> = listed
            .iter()
            .map(|a| self.real.agent_index(&a.id))
            .collect();
        let expected: BTreeSet<usize> = (0..AGENTS)
            .filter(|&a| !self.model.ping_eligible(a, throttled).is_empty())
            .collect();
        assert_eq!(listed, expected, "ping candidates");
        for a in listed {
            let eligible = self.model.ping_eligible(a, throttled);
            let msg = db::enqueue_callback_ping(
                &self.real.pool,
                &self.real.agent_ids[a],
                interval,
                build_ping_payload,
            )
            .await
            .unwrap()
            .unwrap_or_else(|| panic!("listed agent {a} got no reminder"));
            let cb_id = msg.callback_id.expect("reminder names its callback");
            let c = self.model.cbs.iter().position(|cb| cb.id == cb_id).unwrap();
            assert!(eligible.contains(&c), "reminder for ineligible cb {c}");
            if eligible.iter().any(|&e| !self.model.cbs[e].pinged) {
                assert!(!self.model.cbs[c].pinged, "never-pinged cbs come first");
            }
            self.model.cbs[c].pinged = true;
            self.push_msg(msg.id, a, Kind::Reminder(c));
        }
    }

    async fn defer(&mut self, c: usize, clear: bool) {
        let cb = self.model.cbs[c].clone();
        let result = db::defer_callback_reminders(
            &self.real.pool,
            &self.real.agent_ids[cb.responder],
            &cb.id,
            if clear { 0 } else { 3600 },
        )
        .await;
        if cb.status != CbStatus::Pending {
            assert!(
                matches!(result, Err(db::CallbackDeferralError::NotOwnedPending)),
                "defer resolved cb {c}: {result:?}"
            );
            return;
        }
        assert_eq!(result.unwrap().is_some(), !clear);
        self.model.cbs[c].deferred = !clear;
        if !clear {
            self.model.retract_reminders(c);
        }
    }

    async fn tick(&mut self) {
        let pool = &self.real.pool;
        let candidates = db::list_ready_agent_candidates(pool).await.unwrap();
        let ready: BTreeSet<usize> = candidates
            .iter()
            .map(|c| self.real.agent_index(&c.id))
            .collect();
        assert_eq!(ready, self.model.ready(), "ready set");
        assert!(candidates.iter().all(|c| !c.user_priority));
        let executing = db::count_executing_agents(pool).await.unwrap() as usize;
        let model_executing = (0..AGENTS)
            .filter(|&a| self.model.agents[a].status == Status::Executing)
            .count();
        assert_eq!(executing, model_executing, "executing count");
        let slots = available_dispatch_slots(self.model.cap, executing, 0);
        let batch = select_dispatch_batch(candidates, slots, |c| c.user_priority);
        assert_eq!(batch.len(), slots.min(ready.len()), "batch size");
        let selected: BTreeSet<usize> =
            batch.iter().map(|c| self.real.agent_index(&c.id)).collect();
        let urgent = |m: &Model, a: usize| {
            m.queued(a)
                .any(|(_, msg)| matches!(msg.kind, Kind::Std { urgent: true, .. }))
        };
        if ready.difference(&selected).any(|&a| urgent(&self.model, a)) {
            assert!(
                selected.iter().all(|&a| urgent(&self.model, a)),
                "urgent agents dispatch first"
            );
        }

        let mut dispatched = 0;
        for a in selected {
            let claim = claim_dispatch_turn(
                &self.real.pool,
                &self.real.interrupt_map,
                &self.real.agent_ids[a],
            )
            .await
            .unwrap();
            self.model.prune_stale_reminders(a);
            let options = self.model.claim_options(a);
            let Some((claim, _rx)) = claim else {
                assert!(options.is_empty(), "agent {a} not claimed: {options:?}");
                continue;
            };
            let ids: Vec<String> = claim.messages().iter().map(|m| m.id.clone()).collect();
            let got: BTreeSet<usize> = ids
                .iter()
                .map(|id| self.model.msgs.iter().position(|m| &m.id == id).unwrap())
                .collect();
            let head = self.model.msgs.iter().position(|m| m.id == ids[0]).unwrap();
            assert!(
                options.iter().any(|(h, b)| *h == head && *b == got),
                "agent {a} claimed {got:?} (head {head}); allowed {options:?}"
            );
            for i in got {
                self.model.msgs[i].state = MsgState::InFlight;
            }
            self.model.agents[a] = AgentM {
                status: Status::Executing,
                turn_open: true,
            };
            self.turns.insert(a, ids);
            dispatched += 1;
        }
        if dispatched > 0 {
            assert!(
                executing + dispatched <= self.model.cap,
                "cap {} exceeded: {executing}+{dispatched}",
                self.model.cap
            );
        }
    }

    async fn finish_turn(&mut self, agent: usize) {
        if !self.model.agents[agent].turn_open {
            return;
        }
        let ids = self.turns.remove(&agent).unwrap();
        db::mark_messages_processed(&self.real.pool, &ids)
            .await
            .unwrap();
        self.real
            .interrupt_map
            .lock()
            .unwrap()
            .remove(&self.real.agent_ids[agent]);
        let idled = db::transition_turn_end_to_idle(&self.real.pool, &self.real.agent_ids[agent])
            .await
            .unwrap();
        let m = &mut self.model.agents[agent];
        assert_eq!(idled, m.status == Status::Executing, "turn end of {agent}");
        m.turn_open = false;
        if idled {
            m.status = Status::Idle;
        }
        for msg in &mut self.model.msgs {
            if msg.state == MsgState::InFlight && msg.to == agent {
                msg.state = MsgState::Processed;
            }
        }
    }

    async fn check_agreement(&self, step: usize) {
        let pool = &self.real.pool;
        for (a, id) in self.real.agent_ids.iter().enumerate() {
            let sql = "SELECT status FROM agents WHERE id = ?";
            let status: String = scalar(pool, sql, &[id]).await;
            let expected = match self.model.agents[a].status {
                Status::Idle => "idle",
                Status::Executing => "executing",
                Status::Terminated => "terminated",
            };
            assert_eq!(status, expected, "step {step}: agent {a} status");
        }
        for (c, cb) in self.model.cbs.iter().enumerate() {
            let (status, pinged, deferred): (String, bool, bool) = sqlx::query_as(
                "SELECT status, last_pinged_at IS NOT NULL, \
                 reminder_deferred_until IS NOT NULL FROM callbacks WHERE id = ?",
            )
            .bind(&cb.id)
            .fetch_one(pool)
            .await
            .unwrap();
            let expected = match cb.status {
                CbStatus::Pending => "pending",
                CbStatus::Fulfilled => "fulfilled",
                CbStatus::Failed => "failed",
            };
            assert_eq!(status, expected, "step {step}: cb {c} status");
            assert_eq!(pinged, cb.pinged, "step {step}: cb {c} pinged");
            assert_eq!(deferred, cb.deferred, "step {step}: cb {c} deferred");
        }

        let rows: Vec<(String, String, String, Option<String>, bool)> = sqlx::query_as(
            "SELECT id, to_agent, msg_type, callback_id, processed FROM messages ORDER BY id",
        )
        .fetch_all(pool)
        .await
        .unwrap();
        let real: BTreeMap<String, (usize, String, Option<String>, bool)> = rows
            .into_iter()
            .map(|(id, to, ty, cb, processed)| {
                (id, (self.real.agent_index(&to), ty, cb, processed))
            })
            .collect();
        let model: BTreeMap<String, (usize, String, Option<String>, bool)> = self
            .model
            .msgs
            .iter()
            .filter(|m| m.state != MsgState::Deleted)
            .map(|m| {
                let cb = m.kind.callback().map(|c| self.model.cbs[c].id.clone());
                let processed = m.state == MsgState::Processed;
                (
                    m.id.clone(),
                    (m.to, m.kind.msg_type().to_string(), cb, processed),
                )
            })
            .collect();
        assert_eq!(real, model, "step {step}: inbox state");

        for (c, cb) in self.model.cbs.iter().enumerate() {
            let responses = real
                .values()
                .filter(|(_, ty, id, _)| ty == "callback_response" && id.as_ref() == Some(&cb.id))
                .count();
            assert!(responses <= 1, "step {step}: cb {c} answered {responses}x");
        }
    }
}

fn delivered_name(d: &Delivered) -> &'static str {
    match d {
        Delivered::Inbox { .. } => "inbox",
        Delivered::RecipientGone { .. } => "recipient_gone",
        Delivered::User => "user",
        Delivered::System => "system",
        Delivered::SyncSkill => "sync_skill",
    }
}

async fn run(ops: Vec<Op>) {
    let mut h = Harness::new().await;
    for (step, op) in ops.iter().enumerate() {
        h.apply(op).await;
        h.check_agreement(step).await;
    }
}

fn cases() -> u32 {
    std::env::var("PROPTEST_CASES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(48)
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: cases(),
        ..ProptestConfig::default()
    })]

    #[test]
    fn callback_dispatcher_layer_matches_model(ops in prop::collection::vec(op_strategy(), 1..48)) {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(run(ops));
    }
}

#[tokio::test]
async fn idle_dissolution_tracks_live_members_at_commit_not_at_scan() {
    use db::AgentStatus::{Errored, Executing, Idle, Reconnecting};

    let pool = test_pool().await;
    let a = create_test_agent(&pool, "first", None).await;
    let b = create_test_agent(&pool, "second", None).await;
    for id in [&a.id, &b.id] {
        db::set_agent_workstream(&pool, id, Some("group"))
            .await
            .unwrap();
    }
    for status in [Executing, Reconnecting, Errored] {
        let candidates = db::list_idle_workstreams(&pool).await.unwrap();
        assert_eq!(candidates, ["group"]);
        let left = db::transition_agent_status(&pool, &b.id, Idle, status.clone()).await;
        assert!(left.unwrap(), "{status:?}");
        let released = db::dissolve_idle_workstream(&pool, &candidates[0]).await;
        assert!(released.unwrap().is_empty(), "{status:?}");
        let members = db::get_workstream_agents(&pool, "group").await.unwrap();
        assert_eq!(members.len(), 2, "{status:?}");
        let back = db::transition_agent_status(&pool, &b.id, status, Idle).await;
        assert!(back.unwrap());
    }
    assert!(db::force_terminate_agent(&pool, &b.id).await.unwrap());
    let refuse = "CREATE TRIGGER refuse BEFORE INSERT ON pending_notices \
                  BEGIN SELECT RAISE(ABORT, 'fixture'); END";
    exec(&pool, refuse, &[]).await;
    db::dissolve_idle_workstream(&pool, "group")
        .await
        .unwrap_err();
    let members = db::get_workstream_agents(&pool, "group").await.unwrap();
    assert_eq!(members.len(), 1, "nobody leaves without a notice");
    exec(&pool, "DROP TRIGGER refuse", &[]).await;
    let released = db::dissolve_idle_workstream(&pool, "group").await.unwrap();
    let told = "SELECT group_concat(agent_id) FROM pending_notices \
                WHERE kind = 'workstream' AND body LIKE '%\"group\"%'";
    assert_eq!(scalar::<String>(&pool, told, &[]).await, a.id);
    assert_eq!(released, [(a.id, a.title)]);
    let again = db::dissolve_idle_workstream(&pool, "group").await.unwrap();
    assert!(again.is_empty());
    let terminated = db::get_agent(&pool, &b.id).await.unwrap().unwrap();
    assert_eq!(terminated.workstream.as_deref(), Some("group"));
}
