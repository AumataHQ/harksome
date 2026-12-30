//! What the delivery worker needs from a messaging provider, plus the built-in `Simulation`
//! provider. Default dispatch stays simulation; live Unipile V2 dispatch runs only through
//! explicitly authorized routes in `unipile_dispatch::ProductionProvider`.
use super::*;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Message {
    pub workspace_id: Uuid,
    pub action_id: Uuid,
    /// Stable for the life of a touch. The provider must be able to answer for it later.
    pub key: Uuid,
    pub sender_id: Uuid,
    pub channel: String,
    pub recipient: String,
    pub subject: String,
    pub body: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Lookup {
    pub workspace_id: Uuid,
    pub action_id: Uuid,
    /// Stable for the life of a touch.
    pub key: Uuid,
    pub sender_id: Uuid,
}

/// Controls which sender providers the delivery worker gate considers eligible.
/// `SimulationOnly` restricts the worker to `provider = 'simulation'` senders.
/// `UnipileLoopbackOnly` is strictly for explicit local loopback integration tests backed by
/// a validated loopback Unipile client.
/// `SimulationAndAuthorizedLive` is the production worker mode: `simulation` senders always
/// route to `Simulation`, while explicitly live-authorized enabled `unipile` senders may
/// dispatch via live Unipile V2 only when the runtime live gate and exact route allowlist pass.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum DispatchMode {
    SimulationOnly,
    #[allow(dead_code)] // Constructed only by the explicit local loopback Unipile seam.
    UnipileLoopbackOnly,
    SimulationAndAuthorizedLive,
}

#[derive(Clone, Debug, PartialEq)]
pub(super) enum Answer {
    /// The provider took responsibility for the message. It may still fail to arrive.
    Accepted,
    /// The provider says the message arrived.
    Delivered,
    /// The provider says it did not and will not arrive.
    Refused(String),
    /// The provider is certain it never received this key. Say Unknown when in any doubt,
    /// because this answer permits another attempt.
    NotReceived,
    /// Nothing is known. A message may or may not have gone out.
    Unknown,
}

/// Implementations report every error or timeout they cannot interpret as Unknown.
pub(super) trait Provider: Send + Sync + 'static {
    fn send(&self, m: &Message) -> impl Future<Output = Answer> + Send;
    fn lookup(&self, key: Uuid) -> impl Future<Output = Answer> + Send;
    /// Tenant- and action-scoped lookup used by the delivery worker.
    /// Defaults to `lookup(l.key)` for providers keyed solely by touch id.
    fn lookup_in(&self, l: &Lookup) -> impl Future<Output = Answer> + Send {
        self.lookup(l.key)
    }
    /// Gate mode enforced by the worker before claiming or retrying a touch.
    fn dispatch_mode(&self) -> DispatchMode {
        DispatchMode::SimulationOnly
    }
    /// Whether runtime live Unipile V2 dispatch is currently enabled.
    fn live_enabled(&self) -> bool {
        false
    }
    /// Re-evaluate an enabled live Unipile touch against runtime gates, exact route allowlist,
    /// workspace credential allowlist, Unipile account readiness and daily limit.
    fn evaluate_live_hold(
        &self,
        _t: &mut PgConnection,
        _now: DateTime<Utc>,
        _w: Uuid,
        _touch: Uuid,
        current_hold: Option<String>,
    ) -> impl Future<Output = Result<Option<String>>> + Send {
        std::future::ready(Ok(current_hold))
    }
}

/// Contacts nobody. It keeps its own record of what it was given, so another process can ask later.
/// By default it accepts a message and confirms it when asked. A recipient containing `+sim-MODE` changes that:
///
/// | Mode | send | lookup |
/// |---|---|---|
/// | unconfirmed | accepted | still accepted |
/// | bounce | accepted | refused |
/// | refuse | refused every time | refused |
/// | refuse-once | refused, then accepted | confirmed |
/// | noanswer | takes it, never replies | confirmed |
/// | hang | takes it, keeps the caller waiting | confirmed |
/// | lost | loses it without a reply, then accepts | never received, then confirmed |
/// | silent | takes it, never replies | no answer |
///
/// It refuses a key it has already seen with different content.
pub(super) struct Simulation(pub PgPool);

fn mode(recipient: &str) -> &str {
    recipient
        .split_once("+sim-")
        .map_or("", |(_, rest)| rest.split('@').next().unwrap_or(""))
}

impl Simulation {
    async fn take(&self, m: &Message) -> sqlx::Result<Answer> {
        let mode = mode(&m.recipient);
        let content = Sha256::digest(
            serde_json::to_vec(&(m.sender_id, &m.channel, &m.recipient, &m.subject, &m.body))
                .unwrap_or_default(),
        );
        // It deliberately does not remove duplicates, so that a second send would show.
        let state: Option<String> = sqlx::query_scalar(r#"INSERT INTO simulated_messages AS s(key,content,mode,calls,sent,state)
 SELECT $1,$3,$2,1,(state='accepted')::int,state FROM (SELECT CASE WHEN $2 IN ('refuse','refuse-once') THEN 'refused' WHEN $2='lost' THEN 'lost' ELSE 'accepted' END AS state) x
 ON CONFLICT(key) DO UPDATE SET calls=s.calls+1,sent=s.sent+($2<>'refuse')::int,state=CASE WHEN $2='refuse' THEN 'refused' ELSE 'accepted' END
 WHERE s.content=excluded.content RETURNING state"#)
            .bind(m.key).bind(mode).bind(content.to_vec()).fetch_optional(&self.0).await?;
        let Some(state) = state else {
            return Ok(Answer::Refused(
                "this key belongs to another message".into(),
            ));
        };
        Ok(match (state.as_str(), mode) {
            ("refused", _) => Answer::Refused("simulated refusal".into()),
            (_, "hang") => std::future::pending().await,
            ("lost", _) | (_, "noanswer" | "silent") => Answer::Unknown,
            _ => Answer::Accepted,
        })
    }
    async fn recall(&self, key: Uuid) -> sqlx::Result<Answer> {
        let found: Option<(String, String)> =
            sqlx::query_as("SELECT state,mode FROM simulated_messages WHERE key=$1")
                .bind(key)
                .fetch_optional(&self.0)
                .await?;
        Ok(
            match found.as_ref().map(|(s, m)| (s.as_str(), m.as_str())) {
                None | Some(("lost", _)) => Answer::NotReceived,
                Some(("refused", _)) => Answer::Refused("simulated refusal".into()),
                Some((_, "bounce")) => Answer::Refused("simulated bounce".into()),
                Some((_, "silent")) => Answer::Unknown,
                Some((_, "unconfirmed")) => Answer::Accepted,
                Some(_) => Answer::Delivered,
            },
        )
    }
}

impl Provider for Simulation {
    async fn send(&self, m: &Message) -> Answer {
        self.take(m).await.unwrap_or(Answer::Unknown)
    }
    async fn lookup(&self, key: Uuid) -> Answer {
        self.recall(key).await.unwrap_or(Answer::Unknown)
    }
}
