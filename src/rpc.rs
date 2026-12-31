use crate::{
    Failure,
    config::Config,
    policy::{Ban, Blocked, MAX_TASKS, Peer, Policy, Queue, Scan, Status},
};
use reqwest::{Certificate, Client, Identity, StatusCode, Url, redirect};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use std::{
    error::Error,
    io,
    net::Ipv4Addr,
    time::{Duration, Instant},
};

const MAX_SCAN: Duration = Duration::from_secs(45);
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
    id: Option<&'a str>,
    #[serde(borrow)]
    result: Option<&'a RawValue>,
    #[serde(borrow)]
    error: Option<&'a RawValue>,
}

fn result<'a>(
    body: &'a [u8],
    status: StatusCode,
    method: &str,
    id: &str,
) -> Result<&'a RawValue, String> {
    let parsed = serde_json::from_slice::<Envelope>(body);
    if let Ok(envelope) = &parsed
        && let Some(error) = &envelope.error
    {
        // 对端能回显认证头、URL、令牌片段。只映射已知原因，不复制任意错误文本。
        #[derive(Deserialize)]
        struct Detail<'a> {
            message: &'a str,
        }
        let detail = match serde_json::from_str::<Detail>(error.get()).map(|d| d.message) {
            Ok("Unauthorized") => "Unauthorized（请核对 rpc-secret）",
            _ => "远端拒绝请求（可能含敏感信息，已隐藏）",
        };
        return Err(format!("aria2 RPC {method} 错误：{detail}"));
    }
    if !status.is_success() {
        return Err(format!("HTTP {status}"));
    }
    let envelope = parsed.map_err(|_| "RPC 响应解析失败")?;
    if envelope.id.is_some_and(|actual| actual != id) {
        return Err("RPC 响应 ID 不匹配".into());
    }
    envelope
        .result
        .ok_or_else(|| format!("{method} 返回格式异常"))
}

#[derive(Deserialize)]
struct Task {
    gid: String,
}

#[derive(Serialize)]
struct Request<'a, T> {
    jsonrpc: &'static str,
    id: &'a str,
    method: &'a str,
    params: T,
}

#[derive(Serialize)]
#[serde(tag = "methodName", content = "params")]
enum Call<'a> {
    #[serde(rename = "aria2.tellStatus")]
    Status(&'a str, &'a str, [&'static str; 4]),
    #[serde(rename = "aria2.getPeers")]
    Peers(&'a str, &'a str),
}

impl Rpc {
    pub fn new(config: &Config) -> Result<Self, Failure> {
        Self::with_timeout(config, REQUEST_TIMEOUT)
    }

    fn with_timeout(config: &Config, deadline: Duration) -> Result<Self, Failure> {
        const FIX: &str = "检查 RPC URL、TLS 证书及私钥配置";
        let url = Url::parse(&config.url)
            .ok()
            .filter(|url| matches!(url.scheme(), "http" | "https") && url.has_host())
            .ok_or_else(|| Failure::new("RPC URL 格式不正确", FIX))?;
        if config.secret.len() > 4096 {
            return Err(Failure::new("RPC 密钥超过 4096 字节", "检查密钥配置"));
        }
        let skip_verify = config
            .no_verify
            .unwrap_or_else(|| config.ca.is_empty() && local_https(&url));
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

    async fn post(
        &mut self,
        method: &str,
        params: impl Serialize,
    ) -> Result<(StatusCode, Vec<u8>, String), String> {
        self.id = self.id.wrapping_add(1);
        let id = format!("aria2b-{}", self.id);
        let body = serde_json::to_vec(&Request {
            jsonrpc: "2.0",
            id: &id,
            method,
            params,
        })
        .map_err(|_| "无法编码 RPC 请求")?;
        let mut response = self
            .client
            .post(self.url.clone())
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(body)
            .send()
            .await
            .map_err(transport_error)?;
        let status = response.status();
        if status.is_redirection() {
            return Err(format!("HTTP {status}"));
        }
        let mut bytes =
            Vec::with_capacity(response.content_length().unwrap_or(0).min(1024 * 1024) as usize);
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
        Ok((status, bytes, id))
    }

    async fn active(&mut self, config: &Config) -> Result<Vec<String>, String> {
        let method = "aria2.tellActive";
        let (status, bytes, id) = self
            .post(method, (format!("token:{}", config.secret), ["gid"]))
            .await?;
        let raw = result(&bytes, status, method, &id)?;
        let tasks = limited::<Task, MAX_TASKS>(raw)
            .map_err(|_| "aria2.tellActive 返回格式异常或任务过多")?;

        for t in &tasks {
            if t.gid.is_empty() || t.gid.len() > 64 {
                return Err("aria2.tellActive 返回无效的 gid".into());
            }
        }
        Ok(tasks.into_iter().map(|t| t.gid).collect())
    }

    pub async fn scan(
        &mut self,
        config: &Config,
        policy: &mut Policy,
        blocked: &Blocked,
        ipv6: bool,
    ) -> Batch {
        let mut scan = Scan {
            config,
            ipv6,
            blocked,
            queue: Queue::default(),
        };
        // 限制整轮时间，避免大量缓慢响应长时间推迟防火墙检查。
        let result = tokio::time::timeout(MAX_SCAN, self.run(&mut scan, policy))
            .await
            .unwrap_or_else(|_| Err("RPC 扫描超时".into()));
        policy.finish(matches!(result, Ok(Completion::Full)));
        Batch {
            bans: scan.queue.bans,
            result,
        }
    }

    async fn run(
        &mut self,
        scan: &mut Scan<'_>,
        policy: &mut Policy,
    ) -> Result<Completion, String> {
        let gids = self.active(scan.config).await?;
        let active = gids
            .iter()
            .map(String::as_str)
            .collect::<std::collections::HashSet<_>>();
        if active.len() != gids.len() {
            return Err("aria2.tellActive 返回重复的 gid".into());
        }
        policy.retain_active(&active);
        let token = format!("token:{}", scan.config.secret);
        let mut complete = true;
        for chunk in gids.chunks(BATCH) {
            let mut calls = Vec::with_capacity(2 * chunk.len());
            for gid in chunk {
                calls.push(Call::Status(
                    &token,
                    gid,
                    ["numPieces", "pieceLength", "uploadLength", "infoHash"],
                ));
                calls.push(Call::Peers(&token, gid));
            }
            let method = "system.multicall";
            let (status, bytes, id) = self.post(method, [calls]).await?;
            let raw = result(&bytes, status, method, &id)?;
            complete &= evaluate(raw, chunk, policy, scan);
        }
        if complete {
            Ok(Completion::Full)
        } else if policy.has_result() {
            Ok(Completion::Partial)
        } else {
            Err("所有任务查询失败".into())
        }
    }
}

pub enum Completion {
    Full,
    Partial,
}

pub struct Batch {
    pub bans: Vec<Ban>,
    pub result: Result<Completion, String>,
}

const BATCH: usize = 64;

// 同时限制 JSON 字节数和数组长度，避免大量空值将小响应扩展为巨型 Vec。
fn limited<'a, T: Deserialize<'a>, const N: usize>(
    raw: &'a RawValue,
) -> Result<Vec<T>, serde_json::Error> {
    use serde::de::{Deserializer, Error, SeqAccess, Visitor};
    struct List<T, const N: usize>(std::marker::PhantomData<T>);
    impl<'de, T: Deserialize<'de>, const N: usize> Visitor<'de> for List<T, N> {
        type Value = Vec<T>;
        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("bounded array")
        }
        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
            let mut items = Vec::new();
            while let Some(value) = seq.next_element()? {
                if items.len() == N {
                    return Err(A::Error::custom("array too large"));
                }
                items.push(value);
            }
            Ok(items)
        }
    }
    let mut d = serde_json::Deserializer::from_str(raw.get());
    d.deserialize_seq(List::<T, N>(std::marker::PhantomData))
}

fn parse_pair<'a>(pair: &[&'a RawValue]) -> Option<(Status, &'a RawValue)> {
    let [status, peers] = pair else { return None };
    let (status,): (&RawValue,) = serde_json::from_str(status.get()).ok()?;
    if !status.get().starts_with('{') {
        return None;
    }
    let (peers,) = serde_json::from_str(peers.get()).ok()?;
    Some((serde_json::from_str(status.get()).ok()?, peers))
}

fn evaluate(raw: &RawValue, gids: &[String], policy: &mut Policy, scan: &mut Scan<'_>) -> bool {
    let Ok(calls) = limited::<&RawValue, { BATCH * 2 }>(raw) else {
        return false;
    };
    // 长度错位时无法安全地把某个 peer 归属到任务。
    if calls.len() != gids.len() * 2 {
        return false;
    }
    let mut complete = true;
    for (gid, pair) in gids.iter().zip(calls.as_chunks::<2>().0) {
        let Some((status, raw_peers)) = parse_pair(pair) else {
            complete = false;
            continue;
        };
        if status.info_hash.len() > 64 {
            complete = false;
            continue;
        }
        let Ok(rows) = limited::<&RawValue, 100_000>(raw_peers) else {
            complete = false;
            continue;
        };
        let received = rows.len();
        let mut peers = Vec::with_capacity(received);
        for row in rows {
            match serde_json::from_str::<Peer>(row.get()) {
                Ok(peer) => peers.push(peer),
                Err(_) => complete = false,
            }
        }
        policy.evaluate(scan, gid, status, &peers, Instant::now());
        if peers.len() != received {
            policy.mark_incomplete(gid);
        }
    }
    complete
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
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
        assert!(result(br#"{"id":"old","result":[]}"#, StatusCode::OK, "m", "new").is_err());
        for status in [StatusCode::OK, StatusCode::BAD_REQUEST] {
            let error =
                |body: &[u8]| result(body, status, "aria2.tellActive", "001234").unwrap_err();
            assert!(error(br#"{"error":{"message":"Unauthorized"}}"#).contains("rpc-secret"));
            assert!(error(br#"{"error":{"message":"bad gid"}}"#).contains("已隐藏"));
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

    #[test]
    fn malformed_batches_do_not_become_successful_empty_scans() {
        let mut policy = Policy::default();
        let config = Config::default();
        let mut scan = Scan {
            config: &config,
            ipv6: true,
            blocked: &Blocked::default(),
            queue: Queue::default(),
        };
        for fault in [
            json!([]),
            json!([[{}]]),
            json!([{"code":1},[[]]]),
            json!([[{}],{"code":1}]),
            json!([[null], [[]]]),
            json!([[[]], [[]]]),
            json!([[{}], [{}]]),
            json!([[{}], [[]], [{}]]),
            json!({}),
        ] {
            let raw = serde_json::value::to_raw_value(&fault).unwrap();
            assert!(
                !evaluate(&raw, &["one".into()], &mut policy, &mut scan),
                "{fault}"
            );
        }
        let mixed = json!([[{}], [[null, {}, {"ip":false}, {"ip":"198.51.100.2","peerId":"-BN0001-123456789012"}]], {"code": 1},[[]]]);
        let raw = serde_json::value::to_raw_value(&mixed).unwrap();
        assert!(!evaluate(
            &raw,
            &["a".into(), "b".into()],
            &mut policy,
            &mut scan
        ));
        assert_eq!(scan.queue.bans.len(), 1);
        assert_eq!(scan.queue.bans[0].ip.to_string(), "198.51.100.2");
        assert!(limited::<&RawValue, 3>(&raw).is_err());
    }

    enum ReplyEnd {
        Close,
        Reset,
        Hang,
    }

    async fn with_reply(response: &'static [u8], end: ReplyEnd) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let config = Config {
            url: format!("http://{addr}/jsonrpc"),
            ..Config::default()
        };
        let mut rpc = match end {
            ReplyEnd::Hang => Rpc::with_timeout(&config, Duration::from_millis(250)),
            _ => Rpc::new(&config),
        }
        .unwrap();
        let respond = async {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = [0; 4096];
            let _ = stream.read(&mut request).await.unwrap();
            stream.write_all(response).await.unwrap();
            match end {
                ReplyEnd::Close => {}
                ReplyEnd::Reset => stream.set_zero_linger().unwrap(),
                ReplyEnd::Hang => tokio::time::sleep(Duration::from_secs(5)).await,
            }
        };
        // 在同一测试任务中执行，避免模拟服务端的错误被当成正常断流。
        let request = rpc.active(&config);
        tokio::pin!(request);
        tokio::select! {
            result = &mut request => result,
            () = respond => request.await,
        }
        .unwrap_err()
    }

    #[tokio::test]
    async fn deadline_covers_headers_and_body() {
        for bytes in [&b""[..], b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\n{"] {
            assert!(with_reply(bytes, ReplyEnd::Hang).await.contains("超时"));
        }
    }

    #[tokio::test]
    async fn truncated_body_reports_interruption_or_reset() {
        let reply = b"HTTP/1.1 200 OK\r\nContent-Length: 128\r\n\r\n{";
        for end in [ReplyEnd::Close, ReplyEnd::Reset] {
            // 截断响应时，客户端可能先观察到正文提前结束或 TCP 重置。
            let error = with_reply(reply, end).await;
            assert!(
                matches!(
                    error.as_str(),
                    "RPC 请求失败，连接可能已中断" | "RPC 连接被重置"
                ),
                "断流返回意外错误：{error}"
            );
        }
    }

    #[tokio::test]
    async fn reject_redirect_oversize_or_invalid_response() {
        for (reply, reason) in [
            (
                &b"HTTP/1.1 302 Found\r\nLocation: /elsewhere\r\n\r\n"[..],
                "302",
            ),
            (
                b"HTTP/1.1 200 OK\r\nContent-Length: 67108865\r\n\r\n",
                "上限",
            ),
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
            let e = with_reply(reply, ReplyEnd::Close).await;
            assert!(e.contains(reason), "{e} 缺少 {reason}");
        }
    }
}
