//! Bootstrap owner, verified tenant enrollment and single-use browser authentication.
use super::*;
use axum::{extract::DefaultBodyLimit, http::Method};
use std::sync::Arc;
use tokio::sync::Semaphore;

const COOKIE: &str = "__Host-comet_session";

#[derive(Clone)]
pub(super) struct Login {
    workspace: Uuid,
    actor: Uuid,
    email: String,
    origin: String,
    mail: resend::ResendConfig,
    pending: Arc<Semaphore>,
}

type LoginState = (PgPool, Option<Login>);

impl Login {
    pub(super) fn from_env(domain: Option<&str>) -> Option<Self> {
        if ![
            "COMET_LOGIN_WORKSPACE",
            "COMET_LOGIN_ACTOR",
            "COMET_LOGIN_EMAIL",
        ]
        .iter()
        .any(|key| env::var_os(key).is_some())
        {
            return None;
        }
        match Self::configured(
            domain,
            |key| env::var(key).ok(),
            resend::ResendConfig::from_env(),
        ) {
            Ok(login) => Some(login),
            Err(key) => {
                eprintln!("Owner email sign-in disabled. Check {key}.");
                None
            }
        }
    }

    fn configured(
        domain: Option<&str>,
        get: impl Fn(&str) -> Option<String>,
        mail: Result<resend::ResendConfig, String>,
    ) -> Result<Self, &'static str> {
        let uuid = |key: &'static str| {
            get(key)
                .and_then(|raw| raw.parse::<Uuid>().ok())
                .filter(|id| !id.is_nil())
                .ok_or(key)
        };
        Ok(Self {
            origin: format!("https://{}", domain.ok_or("RAILWAY_PUBLIC_DOMAIN")?),
            workspace: uuid("COMET_LOGIN_WORKSPACE")?,
            actor: uuid("COMET_LOGIN_ACTOR")?,
            email: resend::validate_bare_email(
                "login",
                &get("COMET_LOGIN_EMAIL").unwrap_or_default(),
            )
            .map_err(|_| "COMET_LOGIN_EMAIL")?,
            mail: mail
                .map_err(|_| "COMET_RESEND_DELIVERY, COMET_RESEND_FROM and COMET_RESEND_API_KEY")?,
            pending: Arc::new(Semaphore::new(12)),
        })
    }

    fn binding(&self) -> Vec<u8> {
        Sha256::digest(format!("{}\n{}", self.origin, self.email)).to_vec()
    }

    pub(crate) fn origin(&self) -> &str {
        &self.origin
    }
    pub(crate) fn same_origin(&self, h: &HeaderMap) -> bool {
        h.get_all(header::ORIGIN).iter().count() == 1
            && h.get(header::ORIGIN)
                .is_some_and(|v| v == self.origin.as_str())
    }

    pub(super) fn console_request(&self, h: &HeaderMap, method: &Method) -> bool {
        h.get("x-comet-console").is_some_and(|v| v == "1")
            && ((method == Method::GET && !h.contains_key(header::ORIGIN)) || self.same_origin(h))
    }

    async fn issue(&self, db: &PgPool) -> sqlx::Result<Option<String>> {
        let mut tx = db.begin().await?;
        // Serialize requests across replicas before counting recent sends.
        let key:Option<Vec<u8>>=sqlx::query_scalar("SELECT key_hash FROM actors WHERE workspace_id=$1 AND id=$2 AND human AND enabled FOR UPDATE")
            .bind(self.workspace).bind(self.actor).fetch_optional(&mut *tx).await?;
        let Some(key) = key else { return Ok(None) };
        sqlx::query("DELETE FROM owner_sign_ins WHERE created_at < now()-interval '1 day'")
            .execute(&mut *tx)
            .await?;
        let code = secret();
        let issued=sqlx::query("INSERT INTO owner_sign_ins(link_hash,workspace_id,actor_id,binding,actor_key_hash)
            SELECT $1,$2,$3,$4,$5 WHERE (SELECT count(*)<5 AND count(*) FILTER (WHERE created_at>now()-interval '1 minute')=0
              FROM owner_sign_ins WHERE actor_id=$3 AND created_at>now()-interval '15 minutes')")
            .bind(hash(&code)).bind(self.workspace).bind(self.actor).bind(self.binding()).bind(key)
            .execute(&mut *tx).await?.rows_affected();
        tx.commit().await?;
        Ok((issued == 1).then_some(code))
    }

    async fn consume(&self, db: &PgPool, code: &str) -> sqlx::Result<Option<String>> {
        if !valid(code) {
            return Ok(None);
        }
        let session = secret();
        let changed=sqlx::query("UPDATE owner_sign_ins s SET redeemed_at=now(),session_hash=$1
            FROM actors a WHERE s.link_hash=$2 AND s.redeemed_at IS NULL AND s.created_at>now()-interval '15 minutes'
            AND s.workspace_id=$3 AND s.actor_id=$4 AND s.binding=$5
            AND a.id=s.actor_id AND a.workspace_id=s.workspace_id AND a.key_hash=s.actor_key_hash AND a.human AND a.enabled")
            .bind(hash(&session)).bind(hash(code)).bind(self.workspace).bind(self.actor).bind(self.binding())
            .execute(db).await?.rows_affected();
        Ok((changed == 1).then_some(session))
    }

    // Enrollment never creates an account before the recipient proves mailbox
    // ownership. Invitation and signup both use the same single-use challenge.
    async fn enrollment(
        &self,
        db: &PgPool,
        email: &str,
        company: Option<(&str, &str)>,
    ) -> sqlx::Result<Option<String>> {
        let mut tx = db.begin().await?;
        sqlx::query("SELECT pg_advisory_xact_lock(479615827)")
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM enrollment_links WHERE created_at < now()-interval '1 day'")
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM owner_sign_ins WHERE created_at < now()-interval '1 day'")
            .execute(&mut *tx)
            .await?;
        let code = secret();
        let count=sqlx::query("INSERT INTO enrollment_links(link_hash,email,origin,company,kind)
            SELECT $1,$2,$3,$4,$5
            WHERE ($4::text IS NOT NULL OR EXISTS(SELECT FROM workspace_members m JOIN actors a ON a.id=m.actor_id WHERE m.email=$2 AND a.enabled AND a.human))
            AND (SELECT count(*)<100 AND count(*) FILTER(WHERE email=$2)<5
            AND count(*) FILTER(WHERE email=$2 AND created_at>now()-interval '1 minute')=0
            FROM enrollment_links WHERE created_at>now()-interval '15 minutes')")
            .bind(hash(&code)).bind(email).bind(&self.origin).bind(company.map(|c|c.0)).bind(company.map(|c|c.1))
            .execute(&mut *tx).await?.rows_affected();
        tx.commit().await?;
        Ok((count == 1).then_some(code))
    }

    async fn redeem_member(&self, db: &PgPool, code: &str) -> Result<Option<String>> {
        if !valid(code) {
            return Ok(None);
        }
        let mut tx = db.begin().await?;
        let row:Option<(String,Option<String>,Option<String>)>=sqlx::query_as(
            "UPDATE enrollment_links SET used=true WHERE link_hash=$1 AND origin=$2 AND NOT used AND created_at>now()-interval '15 minutes' RETURNING email,company,kind")
            .bind(hash(code)).bind(&self.origin).fetch_optional(&mut *tx).await?;
        let Some((email, name, kind)) = row else {
            return Ok(None);
        };
        let (w, a) = tenants::provision(
            &mut tx,
            &email,
            &name.unwrap_or_default(),
            &kind.unwrap_or_default(),
        )
        .await?;
        let session = secret();
        let inserted=sqlx::query("INSERT INTO owner_sign_ins(link_hash,workspace_id,actor_id,binding,actor_key_hash,redeemed_at,session_hash,member_email)
            SELECT $1,$2,$3,$4,key_hash,now(),$5,$6 FROM actors WHERE id=$3 AND workspace_id=$2 AND enabled AND human")
            .bind(hash(code)).bind(w).bind(a).bind(self.binding()).bind(hash(&session)).bind(email).execute(&mut *tx).await?;
        anyhow::ensure!(inserted.rows_affected() == 1, "Membership unavailable");
        tx.commit().await?;
        Ok(Some(session))
    }
    async fn deliver(&self, db: &PgPool, email: &str, company: Option<(&str, &str)>) {
        let issued = if email == self.email {
            self.issue(db).await
        } else {
            self.enrollment(db, email, company).await
        };
        match issued {
            Ok(Some(code)) => {
                let link = format!("{}/#login={code}", self.origin);
                let accepted = resend::send_login(&self.mail, email, &link).await;
                eprintln!("Sign-in email accepted={accepted}");
            }
            Ok(None) => {}
            Err(_) => eprintln!("Could not issue sign-in link"),
        }
    }
    pub(super) async fn bootstrap(&self, db: &PgPool) -> Result<()> {
        tenants::bootstrap(db, self.workspace, self.actor, &self.email).await
    }
    pub(super) async fn session(&self, db: &PgPool, h: &HeaderMap) -> sqlx::Result<Option<Actor>> {
        let Some(session) = cookie_hash(h) else {
            return Ok(None);
        };
        sqlx::query_as("SELECT a.id,a.workspace_id,a.name,a.human,a.can_write,a.can_publish,a.send_mode,a.autonomy_mode
            FROM owner_sign_ins s JOIN actors a ON a.id=s.actor_id AND a.workspace_id=s.workspace_id AND a.key_hash=s.actor_key_hash
            WHERE s.session_hash=$1 AND s.binding=$4 AND (
            (s.member_email IS NULL AND s.workspace_id=$2 AND s.actor_id=$3)
            OR EXISTS(SELECT 1 FROM workspace_members m WHERE m.email=s.member_email AND m.workspace_id=s.workspace_id AND m.actor_id=s.actor_id))
            AND s.redeemed_at>now()-interval '12 hours' AND a.human AND a.enabled")
            .bind(session).bind(self.workspace).bind(self.actor).bind(self.binding()).fetch_optional(db).await
    }
}

fn secret() -> String {
    format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple())
}
fn hash(value: &str) -> Vec<u8> {
    Sha256::digest(value).to_vec()
}
fn valid(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|b| b.is_ascii_hexdigit())
}
pub(crate) fn cookie_hash(h: &HeaderMap) -> Option<Vec<u8>> {
    h.get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|line| line.split(';'))
        .find_map(|part| {
            let (key, value) = part.trim().split_once('=')?;
            (key == COOKIE && valid(value)).then(|| hash(value))
        })
}
fn cookie(value: &str, age: u32) -> Response {
    (
        StatusCode::NO_CONTENT,
        [(
            header::SET_COOKIE,
            format!("{COOKIE}={value}; Path=/; HttpOnly; Secure; SameSite=Lax; Max-Age={age}"),
        )],
    )
        .into_response()
}

pub(super) fn routes(db: PgPool, login: Option<Login>) -> Router {
    Router::new()
        .route("/auth/config", get(config))
        .route("/auth/request", post(request))
        .route("/auth/redeem", post(redeem))
        .route("/auth/logout", post(logout))
        .layer(DefaultBodyLimit::max(1024))
        .with_state((db, login))
}

async fn config(State((db, login)): State<LoginState>, h: HeaderMap) -> Json<Value> {
    let signed_in = match &login {
        Some(l) => matches!(l.session(&db, &h).await, Ok(Some(_))),
        None => false,
    };
    Json(
        json!({"enabled":login.is_some(),"signed_in":signed_in,"signup":login.is_some() && signup_enabled()}),
    )
}

#[derive(Deserialize)]
struct RequestEmail {
    email: String,
    signup: Option<Value>,
}

async fn request(
    State((db, login)): State<LoginState>,
    h: HeaderMap,
    Json(input): Json<RequestEmail>,
) -> StatusCode {
    let Some(login) = login.filter(|l| l.same_origin(&h)) else {
        return StatusCode::FORBIDDEN;
    };
    // Same acknowledgement for unknown addresses, cooldowns and accepted mail.
    // Never use the request as the destination or the Host header in a link.
    let Ok(email) = resend::validate_bare_email("email", input.email.trim()) else {
        return StatusCode::ACCEPTED;
    };
    let signup = input
        .signup
        .as_ref()
        .filter(|_| signup_enabled())
        .and_then(|s| {
            let kind = s["kind"].as_str()?;
            if !matches!(kind, "agency" | "direct") {
                return None;
            }
            Some((tenants::clean_name(s).ok()?.to_owned(), kind.to_owned()))
        });
    if let Ok(permit) = login.pending.clone().try_acquire_owned() {
        tokio::spawn(async move {
            let _permit = permit;
            login
                .deliver(
                    &db,
                    &email,
                    signup.as_ref().map(|(n, k)| (n.as_str(), k.as_str())),
                )
                .await;
        });
    }
    StatusCode::ACCEPTED
}

#[derive(Deserialize)]
struct Redeem {
    code: String,
}

async fn redeem(
    State((db, login)): State<LoginState>,
    h: HeaderMap,
    Json(input): Json<Redeem>,
) -> Response {
    let Some(login) = login.filter(|l| l.same_origin(&h)) else {
        return StatusCode::FORBIDDEN.into_response();
    };
    match login.consume(&db, &input.code).await {
        Ok(Some(session)) => cookie(&session, 12 * 3600),
        Ok(None) => match login.redeem_member(&db, &input.code).await {
            Ok(Some(session)) => cookie(&session, 12 * 3600),
            Ok(None) => StatusCode::UNAUTHORIZED.into_response(),
            Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
        },
        Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
}

async fn logout(State((db, login)): State<LoginState>, h: HeaderMap) -> Response {
    if !login.is_some_and(|l| l.same_origin(&h)) {
        return StatusCode::FORBIDDEN.into_response();
    }
    if let Some(session) = cookie_hash(&h)
        && sqlx::query("UPDATE owner_sign_ins SET session_hash=NULL WHERE session_hash=$1")
            .bind(session)
            .execute(&db)
            .await
            .is_err()
    {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    cookie("", 0)
}

#[cfg(test)]
#[path = "login_test.rs"]
mod tests;

fn signup_enabled() -> bool {
    env::var("COMET_SIGNUP").as_deref() == Ok("enabled")
}

pub(super) async fn invite(db: &PgPool, email: &str) {
    if let Some(login) = Login::from_env(env::var("RAILWAY_PUBLIC_DOMAIN").ok().as_deref().map(
        |host| {
            if site::production(host) {
                site::APP
            } else {
                host
            }
        },
    )) && let Ok(email) = resend::validate_bare_email("email", email.trim())
    {
        login.deliver(db, &email, None).await;
    }
}
