use crate::{
    Failure,
    config::Config,
    policy::{Ban, Blocked, Peer, Policy, Status},
};
use reqwest::{Certificate, Client, Identity, StatusCode, Url, redirect};
use serde::Deserialize;
use serde_json::{Value, json, value::RawValue};
use std::{error::Error, io, net::Ipv4Addr, time::Duration};

const MAX_BODY: usize = 64 * 1024 * 1024;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

pub struct Rpc {
    client: Client,
    url: Url,
    id: u32,
}

fn local_https(url: &Url) -> bool {
    let host = url.host_str().unwrap_or_default();
    url.scheme() == "https"
        && (matches!(host, "localhost" | "[::1]")
            || host.parse::<Ipv4Addr>().is_ok_and(|ip| ip.is_loopback()))
}

fn transport_error(e: reqwest::Error) -> String {
    // 不输出请求对象、URL、请求体，错误链也可能包含认证信息。
    if e.is_timeout() {
        return "RPC 请求超时".into();
    }
    let mut source = e.source();
    while let Some(err) = source {
        if let Some(err) = err.downcast_ref::<io::Error>() {
            match err.kind() {
                io::ErrorKind::ConnectionRefused => return "RPC 拒绝连接".into(),
                io::ErrorKind::ConnectionReset => return "RPC 连接被重置".into(),
                io::ErrorKind::HostUnreachable => return "RPC 主机不可达".into(),
                io::ErrorKind::TimedOut => return "RPC 请求超时".into(),
                _ => {}
            }
        }
        source = err.source();
    }
    if e.is_connect() {
        "RPC 连接失败，请检查地址、DNS 和 TLS 证书".into()
    } else {
        "RPC 请求失败，连接可能已中断".into()
    }
}

#[derive(Deserialize)]
struct Envelope<'a> {
    #[serde(borrow)]
    result: Option<&'a RawValue>,
    error: Option<Value>,
}

fn result<'a>(
    body: &'a [u8],
    status: StatusCode,
    method: &str,
    secret: &str,
) -> Result<&'a RawValue, String> {
    let parsed = serde_json::from_slice::<Envelope>(body);
    if let Ok(envelope) = &parsed
        && let Some(error) = &envelope.error
    {
        let message = error
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        let detail = if message == "Unauthorized" {
            "Unauthorized（secret 与 aria2 的 rpc-secret 不一致）".to_string()
        } else if message.contains("token:")
            || (!secret.is_empty() && message.contains(secret))
            || message.contains("PRIVATE KEY")
        {
            "错误详情含敏感信息，已隐藏".into()
        } else {
            message
                .chars()
                .filter(|c| !c.is_control())
                .take(256)
                .collect()
        };
        return Err(format!("aria2 RPC {method} 错误：{detail}"));
    }
    if !status.is_success() {
        return Err(format!("HTTP {status}"));
    }
    parsed
        .map_err(|_| "RPC 响应解析失败")?
        .result
        .ok_or_else(|| format!("{method} 返回格式异常"))
}

#[derive(Deserialize)]
struct Task {
    gid: Option<String>,
}

impl Rpc {
    pub fn new(config: &Config) -> Result<Self, Failure> {
        Self::with_timeout(config, REQUEST_TIMEOUT)
    }

    fn with_timeout(config: &Config, deadline: Duration) -> Result<Self, Failure> {
        const FIX: &str = "检查 RPC URL、TLS 证书及私钥配置后重启容器";
        let url = Url::parse(&config.url)
            .ok()
            .filter(|url| matches!(url.scheme(), "http" | "https") && url.has_host())
            .ok_or_else(|| Failure::new("RPC URL 格式不正确", FIX))?;
        let skip_verify = config.no_verify.unwrap_or_else(|| local_https(&url));
        let mut builder = Client::builder()
            .no_proxy()
            .redirect(redirect::Policy::none())
            .timeout(deadline)
            // HTTP 不会跟随重定向，无需读取系统证书库。
            .tls_built_in_root_certs(url.scheme() == "https" && !skip_verify)
            .danger_accept_invalid_certs(skip_verify);
        if let Some(ca) = config.ca()? {
            let certs = Certificate::from_pem_bundle(&ca)
                .ok()
                .filter(|certs| !certs.is_empty())
                .ok_or_else(|| Failure::new("rpc-ca 不是有效的 PEM 证书", FIX))?;
            builder = builder.tls_built_in_root_certs(false);
            for cert in certs {
                builder = builder.add_root_certificate(cert);
            }
        }
        if let Some(pem) = config.identity()? {
            let identity = Identity::from_pem(&pem)
                .map_err(|_| Failure::new("无法加载 RPC 客户端证书或私钥", FIX))?;
            builder = builder.identity(identity);
        }
        let client = builder
            .build()
            .map_err(|_| Failure::new("无法创建 RPC 客户端", FIX))?;
        Ok(Self { client, url, id: 0 })
    }

    async fn post(&mut self, method: &str, params: Value) -> Result<(StatusCode, Vec<u8>), String> {
        self.id = self.id.wrapping_add(1);
        let body = json!({
            "jsonrpc": "2.0", "id": format!("aria2b-{}", self.id), "method": method, "params": params
        });
        let mut response = self
            .client
            .post(self.url.clone())
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(body.to_string())
            .send()
            .await
            .map_err(transport_error)?;
        let status = response.status();
        if status.is_redirection() {
            return Err(format!("HTTP {status}"));
        }
        let mut bytes = Vec::new();
        if response
            .content_length()
            .is_some_and(|n| n > MAX_BODY as u64)
        {
            return Err("RPC 响应体超出上限".into());
        }
        // reqwest 的总超时从连接开始计时，直到最后一块 body 读完。
        while let Some(chunk) = response.chunk().await.map_err(transport_error)? {
            if chunk.len() > MAX_BODY - bytes.len() {
                return Err("RPC 响应体超出上限".into());
            }
            bytes.extend_from_slice(&chunk);
        }
        Ok((status, bytes))
    }

    async fn active(&mut self, config: &Config) -> Result<Vec<String>, String> {
        let method = "aria2.tellActive";
        let (status, bytes) = self
            .post(method, json!([format!("token:{}", config.secret), ["gid"]]))
            .await?;
        let raw = result(&bytes, status, method, &config.secret)?;
        let tasks: Vec<Option<Task>> =
            serde_json::from_str(raw.get()).map_err(|_| "aria2.tellActive 返回格式异常")?;
        Ok(tasks
            .into_iter()
            .flatten()
            .filter_map(|t| t.gid)
            .filter(|s| !s.is_empty())
            .collect())
    }

    pub async fn scan(
        &mut self,
        config: &Config,
        policy: &mut Policy,
        blocked: &Blocked,
    ) -> Result<Vec<Ban>, String> {
        let gids = self.active(config).await?;
        if gids.is_empty() {
            policy.finish(true);
            return Ok(Vec::new());
        }
        let token = format!("token:{}", config.secret);
        let mut calls = Vec::with_capacity(2 * gids.len());
        for gid in &gids {
            calls.push(json!({"methodName":"aria2.tellStatus", "params":[token, gid, ["numPieces", "pieceLength"]]}));
            calls.push(json!({"methodName":"aria2.getPeers", "params":[token, gid]}));
        }
        let method = "system.multicall";
        // system.multicall 只在各子调用中传 token。
        let (status, bytes) = self
            .post(method, Value::Array(vec![Value::Array(calls)]))
            .await?;
        let raw = result(&bytes, status, method, &config.secret)?;
        Ok(evaluate(raw, &gids, config, policy, blocked))
    }
}

fn parse_pair<'a>(pair: &[&'a RawValue]) -> Option<(Status, Vec<&'a RawValue>)> {
    let [status, peers] = pair else { return None };
    let (status,): (&RawValue,) = serde_json::from_str(status.get()).ok()?;
    if !status.get().starts_with('{') {
        return None;
    }
    let status = serde_json::from_str(status.get()).ok()?;
    let (peers,) = serde_json::from_str(peers.get()).ok()?;
    Some((status, peers))
}

// 每对结果独立解析。子调用失败返回 {code,message}，不能清掉该 gid 的累计状态。
fn evaluate(
    raw: &RawValue,
    gids: &[String],
    config: &Config,
    policy: &mut Policy,
    blocked: &Blocked,
) -> Vec<Ban> {
    let calls: Vec<&RawValue> = serde_json::from_str(raw.get()).unwrap_or_default();
    let mut complete = calls.len() == gids.len() * 2;
    let mut queue = Vec::new();
    for (gid, pair) in gids.iter().zip(calls.chunks(2)) {
        let Some((status, peers)) = parse_pair(pair) else {
            complete = false;
            continue;
        };
        // 逐项反序列化，避免复制全任务的 bitfield。坏记录不影响同一 gid 的正常 peer。
        for raw_peer in peers {
            let Ok(peer) = serde_json::from_str::<Peer>(raw_peer.get()) else {
                complete = false;
                continue;
            };
            if let Some(ban) = policy.consider(config, blocked, gid, &status, peer) {
                queue.push(ban);
            }
        }
    }
    policy.finish(complete);
    queue
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

    #[test]
    fn verify_non_loopback_hosts() {
        for s in [
            "https://localhost",
            "https://127.1.2.3:6800",
            "https://[::1]/jsonrpc",
        ] {
            assert!(local_https(&Url::parse(s).unwrap()));
        }
        for s in [
            "https://127.0.0.1.evil.com/",
            "https://localhost.example/",
            "http://127.0.0.1",
            "https://192.168.1.1",
            "https://[::ffff:127.0.0.1]",
        ] {
            assert!(!local_https(&Url::parse(s).unwrap()));
        }
        for s in ["invalid", "ftp://example.org", "file:///etc/passwd"] {
            assert!(
                Rpc::new(&Config {
                    url: s.into(),
                    ..Config::default()
                })
                .is_err()
            );
        }
    }

    #[test]
    fn rpc_errors_override_http_and_hide_credentials() {
        for status in [StatusCode::OK, StatusCode::BAD_REQUEST] {
            let error =
                |body: &[u8]| result(body, status, "aria2.tellActive", "001234").unwrap_err();
            assert!(error(br#"{"error":{"message":"Unauthorized"}}"#).contains("rpc-secret"));
            assert!(error(br#"{"error":{"message":"bad gid"}}"#).contains("bad gid"));
            assert!(!error(br#"{"error":{"message":"echo: 001234"}}"#).contains("001234"));
            assert!(!error(br#"{"error":{"message":"token:other"}}"#).contains("other"));
        }
        assert!(
            result(b"bad", StatusCode::BAD_GATEWAY, "m", "")
                .unwrap_err()
                .contains("502")
        );
        assert!(result(br#"{"result":[]}"#, StatusCode::NOT_MODIFIED, "m", "").is_err());
        for body in ["", "null", "{}", r#"{"result":null}"#, "not-json"] {
            assert!(result(body.as_bytes(), StatusCode::OK, "m", "").is_err());
        }
    }

    fn scan(policy: &mut Policy, raw: Value, gids: &[&str]) -> Vec<Ban> {
        let config = Config {
            pieces: 1,
            wait: 1,
            ..Config::default()
        };
        let raw = serde_json::value::to_raw_value(&raw).unwrap();
        let gids: Vec<String> = gids.iter().map(|s| s.to_string()).collect();
        evaluate(&raw, &gids, &config, policy, &Blocked::default())
    }

    #[test]
    fn partial_batches_preserve_history_and_process_good_gids() {
        let hit = json!([[{"pieceLength":"1024"}], [[{
            "ip":"198.51.100.1","peerId":"-ZZ1234-","bitfield":"00","uploadSpeed":"2096","downloadSpeed":"0"
        }]]]);
        for fault in [
            json!([]),
            json!([[{}]]),
            json!([{"code":1}, [[]]]),
            json!([[{}],{"code":1}]),
            json!([[null], [[]]]),
            json!([[[]], [[]]]),
            json!([[{}], [{}]]),
            json!([[{}], [[]], [{}]]),
            json!({"not":"an array"}),
        ] {
            let mut policy = Policy::default();
            assert!(scan(&mut policy, hit.clone(), &["g"]).is_empty());
            assert!(scan(&mut policy, fault.clone(), &["g"]).is_empty());
            assert_eq!(scan(&mut policy, hit.clone(), &["g"]).len(), 1, "{fault}");
        }
        let mut policy = Policy::default();
        let mixed = json!([[{}], [[null, {}, {"ip":false}, {"ip":"198.51.100.2","peerId":"-BN0001-"}]], {"code": 1},[[]]]);
        let queue = scan(&mut policy, mixed, &["good", "bad"]);
        assert_eq!(queue.len(), 1);
        assert_eq!(queue[0].ip.to_string(), "198.51.100.2");
        assert!(scan(&mut policy, hit.clone(), &["g"]).is_empty());
        assert!(scan(&mut policy, json!([[{}], [[]]]), &["g"]).is_empty());
        assert!(scan(&mut policy, hit, &["g"]).is_empty());
    }

    // 用真实 TCP 对端覆盖只有响应头、慢速 body、断流以及重定向路径。
    async fn with_reply(response: &'static [u8], hanging: bool) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let config = Config {
            url: format!("http://{addr}/jsonrpc"),
            ..Config::default()
        };
        let mut rpc = Rpc::with_timeout(&config, Duration::from_millis(250)).unwrap();
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = [0; 4096];
            let _ = stream.read(&mut request).await.unwrap();
            stream.write_all(response).await.unwrap();
            if hanging {
                tokio::time::sleep(Duration::from_secs(5)).await;
            }
        });
        rpc.active(&config).await.unwrap_err()
    }

    #[tokio::test]
    async fn deadline_covers_headers_and_body() {
        for bytes in [&b""[..], b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\n{"] {
            assert!(with_reply(bytes, true).await.contains("超时"));
        }
    }

    #[tokio::test]
    async fn reject_redirect_oversize_invalid_or_reset() {
        for (reply, reason) in [
            (
                &b"HTTP/1.1 302 Found\r\nLocation: /elsewhere\r\n\r\n"[..],
                "302",
            ),
            (
                b"HTTP/1.1 200 OK\r\nContent-Length: 67108865\r\n\r\n",
                "上限",
            ),
            (b"HTTP/1.1 200 OK\r\nContent-Length: 128\r\n\r\n{", "RPC"),
            (
                b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n{\"result\":{}}",
                "格式异常",
            ),
            (b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n{", "解析失败"),
            (
                b"HTTP/1.1 500 Internal Server Error\r\nConnection: close\r\n\r\nerror",
                "500",
            ),
        ] {
            let e = with_reply(reply, false).await;
            assert!(e.contains(reason), "{e} 缺少 {reason}");
        }
    }
}
