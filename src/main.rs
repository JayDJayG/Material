mod agent;
mod operator;

use std::{env, fs, path::Path, process::Command, time::Duration};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};

const GATEWAY: &str = "http://127.0.0.1:8787";
const BROKER: &str = "127.0.0.1:8788";
const GRANT: &str = "/grant/worker.json";
const COMMENT_KEY: &str = "/comment/key";
const REPO_ID: u64 = 4242;

#[derive(Serialize, Deserialize)]
struct Grant {
    token: String,
    listener_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    github: Option<GitHubRepo>,
}

#[derive(PartialEq, Eq, Serialize, Deserialize)]
struct GitHubRepo {
    name: String,
    id: u64,
}

impl GitHubRepo {
    fn configured() -> Result<Option<Self>> {
        let (name, id) = match (
            env::var("MATERIAL_GITHUB_REPO"),
            env::var("MATERIAL_GITHUB_REPO_ID"),
        ) {
            (Err(env::VarError::NotPresent), Err(env::VarError::NotPresent)) => return Ok(None),
            (Ok(name), Ok(id)) => (name, id),
            _ => bail!("set both MATERIAL_GITHUB_REPO and MATERIAL_GITHUB_REPO_ID"),
        };
        let segment = |s: &str| {
            !s.is_empty()
                && s.bytes()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'.' | b'_'))
        };
        ensure!(
            name.split_once('/')
                .is_some_and(|(o, r)| segment(o) && segment(r)),
            "expected GitHub OWNER/REPO"
        );
        let id = id
            .parse::<u64>()
            .context("invalid numeric GitHub repository ID")?;
        ensure!(id > 0, "expected a positive GitHub repository ID");
        Ok(Some(Self { name, id }))
    }
}

fn grant() -> Result<Grant> {
    Ok(serde_json::from_slice(
        &fs::read(GRANT).context("reading this environment's worker grant")?,
    )?)
}

fn comment_key() -> Result<String> {
    fs::read_to_string(COMMENT_KEY)
        .context("comment signing key missing; set MATERIAL_COMMENT_POLICY on the gateway")
}

fn http() -> ureq::Agent {
    ureq::Agent::config_builder()
        .proxy(None)
        .max_redirects(0)
        .timeout_global(Some(Duration::from_secs(3)))
        .build()
        .into()
}

// Replace the bootstrap process so Docker signals and exit status belong to the service.
fn launch(mut cmd: Command) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        Err(cmd.exec()).context("starting service")
    }
    #[cfg(not(unix))]
    {
        ensure!(cmd.status()?.success(), "service failed");
        Ok(())
    }
}

// Atomik deliberately binds loopback. Only the optional GitHub stack publishes
// this fixed gateway relay; neither the private broker nor a caller-selected target is reachable.
#[tokio::main(flavor = "current_thread")]
async fn github_relay() -> Result<()> {
    use tokio::{
        io::copy_bidirectional,
        net::{TcpListener, TcpStream},
        time::timeout,
    };
    let listener = TcpListener::bind("0.0.0.0:18787").await?;
    loop {
        let (mut client, _) = listener.accept().await?;
        tokio::spawn(async move {
            let copy = async {
                let mut gateway = TcpStream::connect("127.0.0.1:8787").await?;
                copy_bidirectional(&mut client, &mut gateway).await
            };
            if let Ok(Err(e)) = timeout(Duration::from_secs(30), copy).await {
                eprintln!("GitHub gateway relay: {e}");
            }
        });
    }
}

fn main() -> Result<()> {
    let args: Vec<_> = env::args().skip(1).collect();
    let registry = Path::new("/registry");
    match args.first().map(String::as_str) {
        Some("gateway") if args.len() == 1 => {
            operator::bootstrap(registry, Path::new(GRANT), GitHubRepo::configured()?)?;
            if let Some(policy) = env::var_os("MATERIAL_COMMENT_POLICY") {
                operator::enable_comments(registry, Path::new(&policy), Path::new(COMMENT_KEY))?;
            }
            operator::inbox(registry, ["start"])
        }
        Some("broker") if args.len() == 1 => operator::inbox(registry, ["worker", "serve"]),
        Some("outbox-send") if args.len() == 1 => operator::outbox_send(registry, comment_key()?),
        Some("dispatcher") if args.len() == 1 => {
            let mut cmd = Command::new("/supercritical");
            cmd.arg("dispatch")
                .env("ATOMIK_WORKER_TOKEN", grant()?.token);
            launch(cmd)
        }
        Some("publisher") if args.len() == 1 => {
            let mut cmd = Command::new("/supercritical");
            cmd.arg("publish-comments")
                .env("SUPERCRITICAL_COMMENT_SIGNING_KEY", comment_key()?);
            launch(cmd)
        }
        Some("github-relay") if args.len() == 1 => github_relay(),
        Some("github-hook") if args.len() == 1 => operator::github_hook(registry),
        Some("inbox") => operator::inbox(registry, &args[1..]),
        Some("agent") if args.len() == 1 => agent::run(grant()?),
        Some("supercritical") if args.len() == 1 => {
            let grant = grant()?;
            let mut cmd = Command::new("/supercritical");
            cmd.arg("worker")
                .env("ATOMIK_WORKER_TOKEN", grant.token)
                .env("SUPERCRITICAL_LISTENER_ID", grant.listener_id)
                .env(
                    "SUPERCRITICAL_GITHUB_REPO_ID",
                    grant.github.map_or(REPO_ID, |r| r.id).to_string(),
                );
            launch(cmd)
        }
        Some(op @ ("demo" | "send")) if args.len() <= 2 => {
            operator::send(registry, op == "demo", args.get(1).map(String::as_str))
        }
        Some("health") if args.len() == 2 => match args[1].as_str() {
            "gateway" => {
                let mut response = http().get(format!("{GATEWAY}/healthz")).call()?;
                ensure!(response.body_mut().read_to_string()? == "ok", "not ready");
                Ok(())
            }
            "broker" => {
                // This endpoint must exist AND reject unauthenticated claims.
                let result = http()
                    .post(format!("http://{BROKER}/v1/claims"))
                    .content_type("application/json")
                    .send(r#"{"wait_ms":0,"lease_seconds":1}"#);
                ensure!(
                    matches!(result, Err(ureq::Error::StatusCode(401))),
                    "broker not ready"
                );
                Ok(())
            }
            _ => bail!("expected gateway or broker"),
        },
        _ => bail!(
            "usage: material gateway | broker | agent | supercritical | dispatcher | publisher | outbox-send | demo [delivery-id] | send [delivery-id] < issue.json | inbox <args> | health gateway|broker | github-relay | github-hook"
        ),
    }
}
