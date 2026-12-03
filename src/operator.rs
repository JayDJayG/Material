use std::{
    ffi::OsStr,
    fs,
    io::{self, Read, Write},
    path::Path,
    process::Command,
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use atomik_core::{MAX_BODY, MasterKey, Registry, generate_key};
use hmac::{Hmac, Mac};
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::Sha256;
use tempfile::NamedTempFile;

use crate::{GATEWAY, GitHubRepo, Grant, REPO_ID, http, launch};

const COMMENT_SECRET_REF: &str = "SUPERCRITICAL_COMMENT";

#[derive(Serialize, Deserialize)]
struct Binding {
    consumer: String,
    grant: Grant,
    signing_secret: String,
}

fn store(path: &Path, bytes: &[u8]) -> Result<()> {
    let dir = path.parent().context("missing parent directory")?;
    let mut tmp = NamedTempFile::new_in(dir)?;
    tmp.write_all(bytes)?;
    tmp.as_file().sync_all()?;
    tmp.persist(path)?;
    #[cfg(unix)]
    fs::File::open(dir)?.sync_all()?;
    Ok(())
}

fn read_db(dir: &Path) -> Result<Connection> {
    Ok(Connection::open_with_flags(
        dir.join("inbox.db"),
        OpenFlags::SQLITE_OPEN_READ_ONLY,
    )?)
}

fn listen(
    registry: &Registry,
    consumer: String,
    token: String,
    github: Option<GitHubRepo>,
) -> Result<Binding> {
    let spec = if let Some(repo) = &github {
        json!({
            "blueprint":"github", "params":{"events":["issues"]},
            "filter":{"repository":repo.name,"action":"opened"}, "ttl":"30m", "max_events":1
        })
    } else {
        json!({
            "blueprint":"github", "params":{"events":["issues"]},
            "filter":{"repository":"local/fixture"}, "ttl":"7d", "max_events":100
        })
    };
    let created = registry.listen_for(&consumer, serde_json::from_value(spec)?, GATEWAY)?;
    Ok(Binding {
        consumer,
        grant: Grant {
            token,
            listener_id: created.listener_id,
            github,
        },
        signing_secret: created
            .secret
            .context("expected a signed GitHub listener")?,
    })
}

pub fn bootstrap(dir: &Path, grant_path: &Path, github: Option<GitHubRepo>) -> Result<()> {
    let key_path = dir.join("master");
    let db_path = dir.join("inbox.db");
    let binding_path = dir.join("binding.json");
    if !key_path.try_exists()? {
        ensure!(
            !db_path.try_exists()? && !binding_path.try_exists()?,
            "registry key missing; restore the registry volume rather than rotating its key"
        );
        store(&key_path, generate_key()?.as_bytes())?;
    }
    let registry = Registry::open(
        &db_path,
        MasterKey::from_hex(&fs::read_to_string(key_path)?)?,
    )?;
    let binding = if binding_path.try_exists()? {
        let b: Binding = serde_json::from_slice(&fs::read(&binding_path)?)?;
        ensure!(
            b.grant.github == github,
            "registry is bound to another source; use a new Compose project"
        );
        registry.authorize_worker(&b.grant.token)?;
        let source = registry.get(&b.grant.listener_id)?;
        if source["status"] == "active" {
            b
        } else {
            // Supercritical pins one listener ID. Don't switch it past unacknowledged work.
            let pending: bool = read_db(dir)?.query_row(
                "SELECT EXISTS(SELECT 1 FROM jobs WHERE consumer=?1 AND status IN ('pending','leased'))",
                [&b.consumer], |row| row.get(0),
            )?;
            if pending {
                b
            } else {
                listen(&registry, b.consumer, b.grant.token, github)?
            }
        }
    } else {
        // A crash before publishing a first grant must not strand a one-time credential.
        let name = format!("dev-{}", &generate_key()?[..16]);
        let token = registry.add_consumer(&name)?;
        listen(&registry, name, token, github)?
    };
    store(&binding_path, &serde_json::to_vec(&binding)?)?;
    store(grant_path, &serde_json::to_vec(&binding.grant)?)?;
    println!("Atomik worker binding ready: {}", binding.grant.listener_id);
    Ok(())
}

pub fn github_hook(dir: &Path) -> Result<()> {
    let binding: Binding = serde_json::from_slice(&fs::read(dir.join("binding.json"))?)?;
    ensure!(
        binding.grant.github.is_some(),
        "not a live GitHub test listener"
    );
    // The host forwarder needs the listener secret, never the registry key or worker token.
    println!(
        "{}",
        json!({"listener_id":binding.grant.listener_id,"secret":binding.signing_secret})
    );
    Ok(())
}

fn inbox_command(dir: &Path, args: impl IntoIterator<Item = impl AsRef<OsStr>>) -> Result<Command> {
    let mut cmd = Command::new("/inbox");
    cmd.args(args)
        .env("INBOX_DB_PATH", dir.join("inbox.db"))
        .env("INBOX_MASTER_KEY", fs::read_to_string(dir.join("master"))?)
        .env("PUBLIC_BASE_URL", GATEWAY);
    Ok(cmd)
}

pub fn inbox(dir: &Path, args: impl IntoIterator<Item = impl AsRef<OsStr>>) -> Result<()> {
    launch(inbox_command(dir, args)?)
}

/// Lets this environment's worker publish Supercritical's issue comments.
/// Idempotent across restarts; the key is shared only with sender and publisher.
pub fn enable_comments(dir: &Path, policy: &Path, key_path: &Path) -> Result<()> {
    let binding: Binding = serde_json::from_slice(&fs::read(dir.join("binding.json"))?)?;
    let bytes = fs::read(policy).context("reading the comment destination policy")?;
    let manifest: Value = serde_json::from_slice(&bytes)?;
    ensure!(
        manifest["secret_ref"] == COMMENT_SECRET_REF,
        "comment destination must use secret_ref {COMMENT_SECRET_REF}"
    );
    let registry = Registry::open(
        dir.join("inbox.db"),
        MasterKey::from_hex(&fs::read_to_string(dir.join("master"))?)?,
    )?;
    let reference = match registry.install_destination(&bytes) {
        Ok(reference) => reference,
        Err(atomik_core::Error::Invalid("destination version already installed")) => {
            format!(
                "{}@{}",
                manifest["name"].as_str().unwrap_or_default(),
                manifest["version"]
            )
        }
        Err(e) => return Err(e.into()),
    };
    registry.grant_publish(&binding.consumer, &reference)?;
    if !key_path.try_exists()? {
        store(key_path, generate_key()?.as_bytes())?;
    }
    println!("Supercritical may publish to {reference}");
    Ok(())
}

pub fn outbox_send(dir: &Path, key: String) -> Result<()> {
    let mut cmd = inbox_command(dir, ["outbox", "send", "--allow-loopback"])?;
    cmd.env(format!("INBOX_OUTBOX_SECRET_{COMMENT_SECRET_REF}"), key);
    launch(cmd)
}

fn demo_body() -> Result<Vec<u8>> {
    Ok(serde_json::to_vec(&json!({
        "action":"opened", "repository":{"id":REPO_ID,"full_name":"local/fixture"},
        "issue":{"number":1,"updated_at":"2026-01-01T00:00:00Z",
            "labels":[{"name":"service:checkout-demo"},{"name":"env:poc"},{"name":"sev:1"}]}
    }))?)
}

pub fn send(dir: &Path, demo: bool, delivery_id: Option<&str>) -> Result<()> {
    let binding: Binding = serde_json::from_slice(&fs::read(dir.join("binding.json"))?)?;
    ensure!(
        binding.grant.github.is_none(),
        "use GitHub, not the fixture sender, to trigger this listener"
    );
    let body = if demo {
        demo_body()?
    } else {
        let mut bytes = vec![];
        io::stdin()
            .lock()
            .take(MAX_BODY as u64 + 1)
            .read_to_end(&mut bytes)?;
        ensure!(
            bytes.len() <= MAX_BODY,
            "issue exceeds the Atomik body limit"
        );
        bytes
    };
    let mut mac = Hmac::<Sha256>::new_from_slice(binding.signing_secret.as_bytes())?;
    mac.update(&body);
    let id = match delivery_id {
        Some(id) => id.to_owned(),
        None => generate_key()?,
    };
    let url = format!("{GATEWAY}/l/{}", binding.grant.listener_id);
    let mut response = http().post(url)
        .content_type("application/json")
        .header("X-GitHub-Event", "issues")
        .header("X-GitHub-Delivery", id)
        .header("X-Hub-Signature-256", format!("sha256={}", hex::encode(mac.finalize().into_bytes())))
        .send(body.as_slice())
        .map_err(|e| match e {
            ureq::Error::StatusCode(410) => anyhow::anyhow!("listener expired or full: let the agent drain, then compose down and up (keep volumes) to rebind"),
            other => other.into(),
        })?;
    let mut receipt: Value = serde_json::from_slice(&response.body_mut().read_to_vec()?)?;
    if demo {
        let event = receipt["event_id"]
            .as_str()
            .context("fixture did not match")?;
        let db = read_db(dir)?;
        let deadline = Instant::now() + Duration::from_secs(12);
        loop {
            let state: String =
                db.query_row("SELECT status FROM jobs WHERE event_id=?1", [event], |r| {
                    r.get(0)
                })?;
            if state == "acknowledged" {
                break;
            }
            if Instant::now() >= deadline {
                bail!(
                    "Atomik recorded {event}, still {state}; inspect `docker compose logs agent`"
                );
            }
            thread::sleep(Duration::from_millis(150));
        }
        receipt["dispatch_status"] = json!("acknowledged");
    }
    println!("{receipt}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use atomik_core::DeliveryHeaders;

    #[test]
    fn restart_preserves_pending_work_before_rebinding() -> Result<()> {
        let state = tempfile::tempdir()?;
        let dir = state.path();
        let grant = dir.join("worker.json");
        let load = || -> Result<Binding> {
            Ok(serde_json::from_slice(&fs::read(
                dir.join("binding.json"),
            )?)?)
        };
        bootstrap(dir, &grant, None)?;
        let first = load()?;
        let registry = Registry::open(
            dir.join("inbox.db"),
            MasterKey::from_hex(&fs::read_to_string(dir.join("master"))?)?,
        )?;
        let body = demo_body()?;
        let mut mac = Hmac::<Sha256>::new_from_slice(first.signing_secret.as_bytes())?;
        mac.update(&body);
        let signature = format!("sha256={}", hex::encode(mac.finalize().into_bytes()));
        registry.deliver(
            &first.grant.listener_id,
            DeliveryHeaders {
                github_event: Some("issues"),
                github_delivery: Some("fixture"),
                github_signature: Some(&signature),
                ..Default::default()
            },
            &body,
        )?;
        registry.cancel(&first.grant.listener_id)?;
        bootstrap(dir, &grant, None)?;
        assert_eq!(load()?.grant.listener_id, first.grant.listener_id);
        let queue = registry.authorize_worker(&first.grant.token)?;
        let claim = queue.try_claim(60)?.context("missing pending fixture")?;
        queue.acknowledge(&claim.record.event_id, &claim.claim_token)?;
        bootstrap(dir, &grant, None)?;
        let next = load()?;
        assert_ne!(next.grant.listener_id, first.grant.listener_id);
        assert!(next.grant.token == first.grant.token);
        Ok(())
    }

    #[test]
    fn comment_setup_is_idempotent_and_grants_only_this_worker() -> Result<()> {
        let state = tempfile::tempdir()?;
        let dir = state.path();
        bootstrap(dir, &dir.join("worker.json"), None)?;
        let policy = dir.join("policy.json");
        fs::write(
            &policy,
            json!({"schema_version":1, "name":"comments", "version":1, "url":"http://127.0.0.1:8790/",
                "event":"triage.comment", "secret_ref":COMMENT_SECRET_REF, "fields":{"body":"string"}})
            .to_string(),
        )?;
        let key = dir.join("key");
        enable_comments(dir, &policy, &key)?;
        let first = fs::read_to_string(&key)?;
        enable_comments(dir, &policy, &key)?;
        assert_eq!(fs::read_to_string(&key)?, first);
        let grants: u32 =
            read_db(dir)?.query_row("SELECT count(*) FROM publish_grants", [], |r| r.get(0))?;
        assert_eq!(grants, 1);
        Ok(())
    }

    #[test]
    fn never_replaces_a_missing_master_key_for_an_existing_registry() -> Result<()> {
        let state = tempfile::tempdir()?;
        let dir = state.path();
        bootstrap(dir, &dir.join("worker.json"), None)?;
        fs::remove_file(dir.join("master"))?;
        assert!(bootstrap(dir, &dir.join("worker.json"), None).is_err());
        assert!(!dir.join("master").exists());
        Ok(())
    }

    #[test]
    fn live_binding_does_not_accept_fixture_sends_or_silent_scope_changes() -> Result<()> {
        let state = tempfile::tempdir()?;
        let dir = state.path();
        let grant = dir.join("worker.json");
        bootstrap(
            dir,
            &grant,
            Some(GitHubRepo {
                name: "example/test".into(),
                id: 10,
            }),
        )?;
        assert!(send(dir, true, None).is_err());
        assert!(bootstrap(dir, &grant, None).is_err());
        assert!(
            bootstrap(
                dir,
                &grant,
                Some(GitHubRepo {
                    name: "example/test".into(),
                    id: 11
                })
            )
            .is_err()
        );
        Ok(())
    }
}
