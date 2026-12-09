//! Admin commands run inside the container, for example:
//!
//! ```text
//! docker exec -it transflator transflator reset-password admin
//! docker exec transflator transflator list-users
//! ```
//!
//! They work on the same database as the running server, so a forgotten or
//! locked-out account can be recovered without a web login.

use std::io::{BufRead, IsTerminal, Write};

use anyhow::{bail, Context};
use transflator_config::{db, AppConfig};

use crate::accounts;

const USAGE: &str = "\
Usage: transflator [COMMAND]

Without a command, starts the server.

Commands:
  healthcheck                Exit 0 when the running server reports healthy
                             (used by the Docker HEALTHCHECK)
  list-users                 Show the login accounts
  reset-password <username>  Set a new password, end that user's sessions
                             and lift a login lockout. Asks for the password
                             (or reads one line from stdin); leave it empty to
                             generate a random one.
  help                       Show this message";

/// Runs an admin command when one is given. Returns false to start the server.
pub async fn run(config: &AppConfig) -> anyhow::Result<bool> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(cmd) = args.first() else {
        return Ok(false);
    };
    match cmd.as_str() {
        "help" | "--help" | "-h" => println!("{USAGE}"),
        "healthcheck" => healthcheck(config).await?,
        "list-users" => {
            let pool = open(config).await?;
            let users = accounts::list_usernames(&pool).await?;
            if users.is_empty() {
                println!("No accounts yet. Open the web page to create the first one.");
            }
            for u in users {
                println!("{u}");
            }
        }
        "reset-password" => {
            let Some(username) = args.get(1) else {
                bail!("missing username\n\n{USAGE}");
            };
            let pool = open(config).await?;
            let typed = read_password()?;
            let (password, generated) = match typed {
                Some(p) => (p, false),
                None => (random_password(), true),
            };
            accounts::validate_password(&password).map_err(|e| anyhow::anyhow!(e))?;
            if !accounts::reset_password(&pool, username, &password).await? {
                let users = accounts::list_usernames(&pool).await?;
                bail!(
                    "no account named {username:?}. Accounts: {}",
                    if users.is_empty() {
                        "none".to_string()
                    } else {
                        users.join(", ")
                    }
                );
            }
            println!("Password for {username} was reset. Its sessions were logged out and any lockout is lifted.");
            if generated {
                println!("New password: {password}");
                println!("Log in and change it in Settings.");
            }
        }
        other => bail!("unknown command {other:?}\n\n{USAGE}"),
    }
    Ok(true)
}

async fn open(config: &AppConfig) -> anyhow::Result<sqlx::SqlitePool> {
    if !config.db_path.exists() {
        bail!(
            "database not found at {} (has the server run yet?)",
            config.db_path.display()
        );
    }
    db::init_pool(&config.db_path)
        .await
        .with_context(|| format!("failed to open {}", config.db_path.display()))
}

/// Reads the new password: a prompt on a terminal, else one line of stdin.
/// Returns None for an empty answer (generate one instead).
fn read_password() -> anyhow::Result<Option<String>> {
    let stdin = std::io::stdin();
    if stdin.is_terminal() {
        print!("New password (empty = generate one): ");
        std::io::stdout().flush()?;
    }
    let mut line = String::new();
    stdin.lock().read_line(&mut line)?;
    let p = line.trim_end_matches(['\r', '\n']).to_string();
    Ok(if p.is_empty() { None } else { Some(p) })
}

fn random_password() -> String {
    use base64::Engine;
    let mut bytes = [0u8; 15];
    rand::fill(&mut bytes);
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

/// Ask the local server for `/api/healthz`. Fails (non-zero exit) on any
/// error, timeout or non-2xx answer, so `docker ps` shows the container as
/// unhealthy.
async fn healthcheck(config: &AppConfig) -> anyhow::Result<()> {
    let url = format!("http://127.0.0.1:{}/api/healthz", config.port);
    let resp = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(5))
        .build()?
        .get(&url)
        .send()
        .await
        .with_context(|| format!("server not reachable at {url}"))?;
    let status = resp.status();
    let body = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        bail!("unhealthy ({status}): {body}");
    }
    println!("{body}");
    Ok(())
}
