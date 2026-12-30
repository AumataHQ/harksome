use super::*;
use sqlx::PgConnection;

async fn new_actor(
    db: &mut PgConnection,
    workspace: Uuid,
    name: &str,
    human: bool,
) -> Result<(Uuid, String)> {
    let key = format!("cmt_{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
    let id=sqlx::query_scalar("INSERT INTO actors(workspace_id,name,key_hash,human,can_write,send_mode) VALUES($1,$2,$3,$4,true,$5) RETURNING id")
 .bind(workspace).bind(name).bind(Sha256::digest(key.as_bytes()).to_vec()).bind(human).bind(if human{"deny"}else{"review"}).fetch_one(db).await?;
    Ok((id, key))
}

pub async fn agent(db: &PgPool, w: Uuid, name: &str) -> Result<()> {
    let mut t = db.begin().await?;
    let (id, key) = new_actor(&mut t, w, name, false).await?;
    t.commit().await?;
    println!("{}", json!({"agent_id":id,"agent_token":key}));
    Ok(())
}

pub async fn init(db: &PgPool, name: &str) -> Result<()> {
    let mut t = db.begin().await?;
    let w: Uuid = sqlx::query_scalar("INSERT INTO workspaces(name) VALUES ($1) RETURNING id")
        .bind(name)
        .fetch_one(&mut *t)
        .await?;
    let (owner, human) = new_actor(&mut t, w, "Workspace owner", true).await?;
    let (agent, token) = new_actor(&mut t, w, "Codex", false).await?;
    if env::var("COMET_SEED").as_deref() == Ok("1") {
        for (person, company, email, notes) in [
            (
                "Priya Shah",
                "Juniper Works",
                "priya@juniper.example",
                "Requested a one-page overview of onboarding. Prefers email.",
            ),
            (
                "Sam Rivera",
                "Northline IT",
                "sam@northline.example",
                "Interested in improving response times. Prefers a short call on Thursday.",
            ),
            (
                "Jamie Chen",
                "Atlas Grove",
                "jamie@atlas.example",
                "Asked about pricing for a 25-person team. No pricing has been approved.",
            ),
            (
                "Noor Harris",
                "Tern Systems",
                "noor@tern.example",
                "Referral from a local founder. Asked for an introduction next month.",
            ),
            (
                "Elena Park",
                "Riverstone",
                "elena@riverstone.example",
                "Existing customer. Exclude from prospecting.",
            ),
            (
                "Isaac Miller",
                "Hearth Labs",
                "isaac@hearth.example",
                "Met at the operations meetup. Wants a technical overview.",
            ),
            (
                "Avery Brooks",
                "Lakeview IT",
                "avery@lakeview.example",
                "Requested a pause on all communication.",
            ),
            (
                "Drew Reed",
                "Orbit Studio",
                "drew@orbit.example",
                "Exploring options for a new remote team.",
            ),
        ] {
            let id:Uuid=sqlx::query_scalar("INSERT INTO contacts(workspace_id,name,company,email,notes,suppressed) VALUES($1,$2,$3,$4,$5,$6) RETURNING id").bind(w).bind(person).bind(company).bind(email).bind(notes).bind(person.starts_with("Avery")||person.starts_with("Elena")).fetch_one(&mut *t).await?;
            sqlx::query("INSERT INTO events(workspace_id,actor_id,contact_id,kind,detail) VALUES($1,$2,$3,'contact.created',$4)").bind(w).bind(owner).bind(id).bind(json!({"name":person,"source":"fictional demo"})).execute(&mut *t).await?;
        }
    }
    t.commit().await?;
    println!(
        "{}",
        json!({"workspace_id":w,"human_token":human,"agent_id":agent,"agent_token":token})
    );
    Ok(())
}
