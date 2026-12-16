use std::sync::Mutex;
use std::time::Instant;

use protocol::notification;
use reqwest::redirect::Policy;
use reqwest::{Client, RequestBuilder};

use super::*;

const DEVICE_LIFETIME: Duration = Duration::from_secs(900);
const SIGN_IN: &str = "https://github.com/login/device";

pub(super) struct GitHub {
    client: Client,
    client_id: String,
    device_url: String,
    token_url: String,
    user_url: String,
    starts: Mutex<Vec<Instant>>,
    active: Semaphore,
}

#[derive(Deserialize)]
struct Device {
    device_code: String,
    user_code: String,
    expires_in: u64,
    interval: Option<u64>,
}

#[derive(Deserialize)]
struct Account {
    id: i64,
    login: String,
}

async fn response<T: serde::de::DeserializeOwned>(request: RequestBuilder) -> Result<T> {
    let mut response = request
        .header("Accept", "application/json")
        .send()
        .await?
        .error_for_status()?;
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        ensure!(
            body.len() + chunk.len() <= 64 * 1024,
            "oversized GitHub response"
        );
        body.extend_from_slice(&chunk);
    }
    Ok(serde_json::from_slice(&body)?)
}

impl GitHub {
    pub(super) fn new(client_id: String) -> Result<Self> {
        ensure!(
            !client_id.is_empty()
                && client_id.len() <= 128
                && client_id
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c)),
            "invalid TEAMMATES_GITHUB_CLIENT_ID"
        );
        Ok(Self {
            client: Client::builder()
                .user_agent("Teammates")
                .redirect(Policy::none())
                .timeout(TIMEOUT)
                .build()?,
            client_id,
            device_url: "https://github.com/login/device/code".into(),
            token_url: "https://github.com/login/oauth/access_token".into(),
            user_url: "https://api.github.com/user".into(),
            starts: Mutex::new(Vec::new()),
            active: Semaphore::new(16),
        })
    }

    async fn poll(&self, device: &Device) -> Result<Account> {
        let mut interval = device.interval.unwrap_or(5).clamp(1, 900);
        loop {
            tokio::time::sleep(Duration::from_secs(interval)).await;
            let token: Value = response(self.client.post(&self.token_url).form(&[
                ("client_id", self.client_id.as_str()),
                ("device_code", device.device_code.as_str()),
                ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
            ]))
            .await?;
            match token["error"].as_str() {
                Some("authorization_pending") => continue,
                Some("slow_down") => {
                    interval = (interval + 5)
                        .max(token["interval"].as_u64().unwrap_or_default())
                        .min(900);
                    continue;
                }
                Some(_) => anyhow::bail!("GitHub authorization failed"),
                None => {}
            }
            // Keep the access token inside this exchange. A client cannot supply
            // a login, a personal access token or an alternative verification URL.
            let access = token["access_token"]
                .as_str()
                .filter(|s| !s.is_empty())
                .context("missing access token")?;
            let user: Account =
                response(self.client.get(&self.user_url).bearer_auth(access)).await?;
            ensure!(
                user.id > 0
                    && (1..=100).contains(&user.login.len())
                    && user
                        .login
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || b"-_".contains(&c)),
                "invalid GitHub user"
            );
            return Ok(user);
        }
    }

    pub(super) async fn login(
        &self,
        socket: &mut WebSocketStream<TcpStream>,
    ) -> Result<Arc<Member>> {
        let _permit = self.active.try_acquire()?;
        {
            let mut starts = self
                .starts
                .lock()
                .map_err(|_| anyhow::anyhow!("sign-in limit unavailable"))?;
            starts.retain(|start| start.elapsed() < Duration::from_secs(60));
            ensure!(starts.len() < 20, "too many sign-in attempts");
            starts.push(Instant::now());
        }
        let device: Device = response(
            self.client
                .post(&self.device_url)
                .form(&[("client_id", &self.client_id)]),
        )
        .await?;
        let expires = DEVICE_LIFETIME.min(Duration::from_secs(device.expires_in));
        let prompt = notification(
            "auth.github",
            json!({"user_code": device.user_code, "verification_uri": SIGN_IN,"expires_in":expires.as_secs()}),
        );
        timeout(TIMEOUT, socket.send(Message::text(prompt.to_string()))).await??;
        let exchange = timeout(expires, self.poll(&device));
        tokio::pin!(exchange);
        let mut heartbeat = tokio::time::interval(Duration::from_secs(25));
        heartbeat.tick().await;
        let user = loop {
            tokio::select! {
                result = &mut exchange => break result??,
                _ = heartbeat.tick() => timeout(TIMEOUT,socket.send(Message::Ping(Default::default()))).await??,
                message = socket.next() => match message.context("client disconnected")?? {
                    Message::Pong(_) => {},
                    Message::Ping(_) => timeout(TIMEOUT, socket.flush()).await??,
                    _ => anyhow::bail!("sign-in interrupted"),
                }
            }
        };
        timeout(
            TIMEOUT,
            socket.send(Message::text(
                notification("auth.ready", json!({})).to_string(),
            )),
        )
        .await??;
        Ok(Arc::new(Member {
            github_id: Some(user.id),
            name: user.login,
            ..Member::default()
        }))
    }
}

pub(super) async fn wait_for_login<S: AsyncRead + AsyncWrite + Unpin>(
    socket: &mut WebSocketStream<S>,
) -> Result<()> {
    let mut prompted = false;
    while let Some(message) = socket.next().await {
        match message? {
            Message::Ping(_) => socket.flush().await?,
            Message::Pong(_) => {}
            Message::Text(text) => {
                let frame: Value = serde_json::from_str(&text)?;
                match frame["event"].as_str() {
                    Some("auth.github") if !prompted => {
                        let code = frame["data"]["user_code"]
                            .as_str()
                            .context("missing user code")?;
                        ensure!(
                            code.len() == 9
                                && code.as_bytes().get(4) == Some(&b'-')
                                && code.bytes().enumerate().all(|(i, b)| i == 4
                                    || b.is_ascii_uppercase()
                                    || b.is_ascii_digit()),
                            "invalid GitHub code"
                        );
                        let event = notification(
                            "auth.github",
                            json!({"verification_uri":SIGN_IN,"user_code":code}),
                        );
                        let mut stdout = tokio::io::stdout();
                        stdout.write_all(format!("{event}\n").as_bytes()).await?;
                        stdout.flush().await?;
                        prompted = true;
                    }
                    Some("auth.ready") if prompted => return Ok(()),
                    _ => anyhow::bail!("unexpected sign-in response"),
                }
            }
            _ => break,
        }
    }
    anyhow::bail!("GitHub sign-in ended")
}

#[cfg(test)]
#[path = "github_tests.rs"]
mod tests;
