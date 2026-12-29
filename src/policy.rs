use crate::{config::Config, log, peer_id};
use hashlink::LinkedHashMap;
use serde::{Deserialize, Deserializer};
use std::{
    net::IpAddr,
    time::{Duration, Instant},
};

const MAX_PEER_STATE: usize = 50_000;
pub const MAX_BLOCKED_IPS: usize = 200_000;

pub fn eligible(ip: IpAddr, ipv6: bool) -> bool {
    match ip {
        IpAddr::V4(v4) => !(v4.is_loopback() || v4.is_private() || v4.is_link_local()),
        IpAddr::V6(v6) => {
            ipv6 && match v6.to_ipv4_mapped() {
                Some(v4) => eligible(IpAddr::V4(v4), ipv6),
                None => !(v6.is_loopback() || v6.is_unique_local() || v6.is_unicast_link_local()),
            }
        }
    }
}

// aria2 通常用 JSON 字符串表示数字。兼容数字形式，缺失和非法值按 0 处理。
fn number<'de, D: Deserializer<'de>>(d: D) -> Result<f64, D::Error> {
    let v = serde_json::Value::deserialize(d)?;
    Ok(v.as_f64()
        .or_else(|| v.as_str()?.trim().parse().ok())
        .filter(|n| n.is_finite())
        .unwrap_or_default())
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
pub struct Status {
    #[serde(deserialize_with = "number")]
    pub piece_length: f64,
    #[serde(deserialize_with = "number")]
    pub num_pieces: f64,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
pub struct Peer {
    pub ip: String,
    pub peer_id: String,
    pub bitfield: String,
    #[serde(deserialize_with = "number")]
    pub upload_speed: f64,
    #[serde(deserialize_with = "number")]
    pub download_speed: f64,
}

pub struct Ban {
    pub ip: IpAddr,
    pub label: String,
}

#[derive(Default)]
pub struct Blocked(LinkedHashMap<IpAddr, Instant>);

impl Blocked {
    pub fn remember(&mut self, ip: IpAddr, seconds: u64) {
        if let Some(until) = Instant::now().checked_add(Duration::from_secs(seconds)) {
            self.0.replace(ip, until);
            if self.0.len() > MAX_BLOCKED_IPS {
                self.0.pop_front();
            }
        }
    }

    pub fn contains(&self, ip: IpAddr) -> bool {
        self.0.get(&ip).is_some_and(|until| *until > Instant::now())
    }

    pub fn prune(&mut self) {
        let now = Instant::now();
        self.0.retain(|_, until| *until > now);
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }
}

#[derive(Default)]
struct Progress {
    uploaded: f64,
    wait: u64,
    seen: bool,
}

type Key = (String, String, IpAddr);

#[derive(Default)]
pub struct Policy {
    states: LinkedHashMap<Key, Progress>,
}

impl Policy {
    // 不为每轮所有活跃 peer 另建副本，只在有状态的条目上记录是否出现。
    pub fn finish(&mut self, complete: bool) {
        self.states.retain(|_, state| {
            let seen = std::mem::take(&mut state.seen);
            !complete || seen
        });
    }

    pub fn consider(
        &mut self,
        config: &Config,
        blocked: &Blocked,
        gid: &str,
        status: &Status,
        peer: Peer,
    ) -> Option<Ban> {
        let ip = peer.ip.parse().ok()?;
        if !eligible(ip, config.ipv6) {
            return None;
        }
        let key = (gid.to_owned(), peer.peer_id, ip);
        if blocked.contains(ip) {
            if let Some(s) = self.states.get_mut(&key) {
                s.seen = true;
            }
            return None;
        }
        let client = peer_id::detect(&key.1);
        let direct = client.matches(&config.block);
        if !direct {
            if !client.matches(&config.monitor)
                || peer.upload_speed <= 1024.0
                || status.piece_length <= 0.0
                || peer
                    .bitfield
                    .bytes()
                    .any(|b| matches!(b, b'1'..=b'9' | b'a'..=b'f' | b'A'..=b'F'))
            {
                self.states.remove(&key);
                return None;
            }

            // get_mut 保持插入顺序。不能使用会将已有元素移至队尾的 or_default。
            if !self.states.contains_key(&key) {
                if self.states.len() >= MAX_PEER_STATE {
                    self.states.pop_front();
                }
                self.states.insert(key.clone(), Progress::default());
            }
            let state = self.states.get_mut(&key)?;
            state.seen = true;
            state.uploaded += peer.upload_speed * config.interval.as_millis() as f64 / 1000.0;
            let pieces = state.uploaded / status.piece_length;
            if pieces <= config.pieces as f64 {
                return None;
            }
            if peer.download_speed != 0.0 {
                state.wait = 0;
                return None;
            }
            state.wait += 1;
            if state.wait <= config.wait {
                return None;
            }
            log::info(format_args!(
                "封禁疑似无进度上传 BT peer：{ip}，已上传约 {pieces:.2} 个分片，对方进度仍为 0/{}，连续异常 {} 次（阈值 {}）",
                status.num_pieces, state.wait, config.wait
            ));
        }
        // 入队就重置，ipset 临时故障时也须重新累计。
        self.states.remove(&key);
        let label = if client.name == "unknown"
            && config
                .block
                .iter()
                .any(|k| k.eq_ignore_ascii_case("unknown"))
        {
            "Unknown".into()
        } else {
            client.label()
        };
        Some(Ban { ip, label })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> (Status, Peer) {
        let status = Status {
            piece_length: 10_240.0,
            num_pieces: 100.0,
        };
        let peer = Peer {
            ip: "203.0.113.1".into(),
            peer_id: "-ZZ1234-".into(),
            upload_speed: 2048.0,
            download_speed: 0.0,
            bitfield: "0000".into(),
        };
        (status, peer)
    }

    #[test]
    fn protect_private_loopback_link_local_and_mapped() {
        let mut policy = Policy::default();
        let config = Config {
            ipv6: true,
            ..Config::default()
        };
        let blocked = Blocked::default();
        for ip in [
            "127.99.1.1",
            "10.0.0.1",
            "172.16.0.1",
            "172.31.255.255",
            "192.168.1.1",
            "169.254.255.255",
            "::1",
            "fc01::1",
            "fdff::1",
            "fe80::a",
            "febf::1",
            "::ffff:10.0.0.1",
            "::ffff:c0a8:202",
            "::ffff:127.1.2.3",
            "invalid",
            "-exist",
        ] {
            for peer_id in ["-XL1234-", "-ZZ1234-"] {
                let (status, mut peer) = fixture();
                peer.ip = ip.into();
                peer.peer_id = peer_id.into();
                assert!(
                    policy
                        .consider(&config, &blocked, "g", &status, peer)
                        .is_none(),
                    "{ip}"
                );
            }
        }
        assert!(policy.states.is_empty());
        for ip in [
            "100.64.0.1",
            "172.15.255.255",
            "172.32.0.0",
            "198.51.100.2",
            "2001:db8::1",
        ] {
            assert!(eligible(ip.parse().unwrap(), true), "{ip}");
        }
        assert!(!eligible("2001:db8::1".parse().unwrap(), false));
    }

    #[test]
    fn exact_threshold_partial_failure_and_failed_ban() {
        let config = Config::default();
        let mut policy = Policy::default();
        for i in 1..=18 {
            if i == 8 {
                policy.finish(false);
                continue;
            }
            let (status, peer) = fixture();
            let ban = policy.consider(&config, &Blocked::default(), "g", &status, peer);
            assert_eq!(ban.is_some(), i == 17, "round {i}");
            // 模拟入队后的 ipset add 失败，第 18 轮必须从头累计。
            if i == 17 {
                assert!(policy.states.is_empty());
            }
            policy.finish(true);
        }
        policy.finish(true);
        assert!(policy.states.is_empty());
    }

    #[test]
    fn download_resets_wait_and_progress_clears_all() {
        let mut policy = Policy::default();
        let config = Config {
            pieces: 1,
            wait: 1,
            ..Config::default()
        };
        for i in 1..=7 {
            let (status, mut peer) = fixture();
            if i == 3 {
                peer.download_speed = 50.0;
            }
            if i == 5 {
                peer.bitfield = "000A".into();
            }
            assert!(
                policy
                    .consider(&config, &Blocked::default(), "g", &status, peer)
                    .is_none()
            );
            policy.finish(true);
            assert_eq!(policy.states.len(), usize::from(i != 5));
        }
    }

    #[test]
    fn skip_unmonitored_slow_or_missing_piece_length() {
        let mut policy = Policy::default();
        for i in 0..4 {
            let (mut status, mut peer) = fixture();
            match i {
                0 => peer.upload_speed = 1024.0,
                1 => status.piece_length = 0.0,
                2 => peer.peer_id = "-qB0001-".into(),
                _ => peer.bitfield = "0".repeat(8192) + "f",
            }
            assert!(
                policy
                    .consider(&Config::default(), &Blocked::default(), "g", &status, peer)
                    .is_none()
            );
            assert!(policy.states.is_empty());
        }
    }

    #[test]
    fn peer_key_separates_gid_id_and_address() {
        let mut policy = Policy::default();
        for (gid, id, ip) in [
            ("a", "x", "203.0.113.1"),
            ("b", "x", "203.0.113.1"),
            ("b", "y", "203.0.113.1"),
            ("b", "y", "203.0.113.2"),
        ] {
            let (status, mut peer) = fixture();
            peer.peer_id = id.into();
            peer.ip = ip.into();
            policy.consider(&Config::default(), &Blocked::default(), gid, &status, peer);
        }
        assert_eq!(policy.states.len(), 4);
    }

    #[test]
    fn blocked_ip_expires_and_is_not_requeued() {
        let mut blocked = Blocked::default();
        let (status, mut peer) = fixture();
        peer.peer_id = "-XL1234-".into();
        let ip = peer.ip.parse().unwrap();
        blocked.remember(ip, 60);
        assert!(blocked.contains(ip));
        assert!(
            Policy::default()
                .consider(&Config::default(), &blocked, "g", &status, peer)
                .is_none()
        );
        blocked.remember(ip, 0);
        assert!(!blocked.contains(ip));
        blocked.prune();
        assert_eq!(blocked.len(), 0);
    }

    #[test]
    fn capacities_evict_oldest_inserted() {
        let mut blocked = Blocked::default();
        let ip = |i: u32| IpAddr::from(i.to_be_bytes());
        for i in 0..MAX_BLOCKED_IPS as u32 {
            blocked.remember(ip(i), 3600);
        }
        blocked.remember(ip(0), 1);
        blocked.remember(ip(MAX_BLOCKED_IPS as u32), 60);
        assert!(!blocked.contains(ip(0)));
        assert_eq!(blocked.len(), MAX_BLOCKED_IPS);

        let mut policy = Policy::default();
        let config = Config::default();
        for i in (0..MAX_PEER_STATE).chain([0, MAX_PEER_STATE]) {
            let (status, peer) = fixture();
            policy.consider(&config, &blocked, &i.to_string(), &status, peer);
        }
        assert_eq!(policy.states.len(), MAX_PEER_STATE);
        assert_eq!(policy.states.front().unwrap().0.0, "1");
    }
}
