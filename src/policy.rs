use crate::{config::Config, peer_id};
use hashlink::LinkedHashMap;
use serde::{Deserialize, Deserializer};
use std::{
    borrow::Cow,
    collections::HashSet,
    net::IpAddr,
    time::{Duration, Instant},
};

const MAX_PEER_STATE: usize = 50_000;
pub const MAX_BLOCKED_IPS: usize = 200_000;
pub const MAX_TASKS: usize = 8192;
const STALE: Duration = Duration::from_secs(600);
const WINDOW: Duration = Duration::from_secs(10);

pub fn eligible(ip: IpAddr, ipv6: bool) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            !(v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_multicast()
                || v4.is_broadcast())
        }
        IpAddr::V6(v6) => {
            ipv6 && match v6.to_ipv4_mapped() {
                Some(v4) => eligible(IpAddr::V4(v4), ipv6),
                None => {
                    !(v6.is_loopback()
                        || v6.is_unique_local()
                        || v6.is_unicast_link_local()
                        || v6.is_multicast()
                        || v6.is_unspecified())
                }
            }
        }
    }
}

// aria2 用字符串表示数值。未知和损坏的值不能作为「下载速度为零」的证据。
fn number<'de, D: Deserializer<'de>>(d: D) -> Result<Option<u64>, D::Error> {
    let raw = <&serde_json::value::RawValue>::deserialize(d)?.get();
    let text = raw
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .unwrap_or(raw);
    Ok(text.parse().ok())
}

#[derive(Deserialize, Default, PartialEq)]
#[serde(default, rename_all = "camelCase")]
pub struct Status {
    #[serde(deserialize_with = "number")]
    piece_length: Option<u64>,
    #[serde(deserialize_with = "number")]
    num_pieces: Option<u64>,
    #[serde(deserialize_with = "number")]
    upload_length: Option<u64>,
    pub info_hash: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Peer<'a> {
    ip: IpAddr,
    #[serde(borrow)]
    peer_id: Cow<'a, str>,
    #[serde(default, borrow)]
    bitfield: Cow<'a, str>,
    #[serde(default, deserialize_with = "number")]
    upload_speed: Option<u64>,
    #[serde(default, deserialize_with = "number")]
    download_speed: Option<u64>,
    #[serde(default, deserialize_with = "number")]
    port: Option<u64>,
    #[serde(default, borrow)]
    am_choking: Cow<'a, str>,
    #[serde(default, borrow)]
    seeder: Cow<'a, str>,
}

pub struct Ban {
    pub ip: IpAddr,
    id: [u8; 20],
    direct: bool,
}

impl Ban {
    pub fn label(&self) -> String {
        let mut label = peer_id::label(&self.id);
        if !self.direct {
            label.push_str("，持续无进度");
        }
        label
    }
}

#[derive(Default)]
pub struct Queue {
    pub bans: Vec<Ban>,
    queued: HashSet<IpAddr>,
}

#[derive(Default)]
pub struct Blocked {
    entries: LinkedHashMap<IpAddr, Instant>,
    earliest: Option<Instant>,
}

impl Blocked {
    pub fn remember(&mut self, ip: IpAddr, seconds: u64) {
        if let Some(until) = Instant::now().checked_add(Duration::from_secs(seconds)) {
            self.earliest = Some(self.earliest.map_or(until, |earliest| earliest.min(until)));
            self.entries.replace(ip, until);
            if self.entries.len() > MAX_BLOCKED_IPS {
                self.entries.pop_front();
            }
        }
    }

    pub fn contains(&self, ip: IpAddr) -> bool {
        self.entries
            .get(&ip)
            .is_some_and(|until| *until > Instant::now())
    }

    pub fn prune(&mut self) {
        let now = Instant::now();
        if self.earliest.is_none_or(|time| time > now) {
            return;
        }
        self.earliest = None;
        self.entries.retain(|_, until| {
            if *until <= now {
                return false;
            }
            self.earliest = Some(self.earliest.map_or(*until, |e| e.min(*until)));
            true
        });
        if self.entries.is_empty() && self.entries.capacity() > 4096 {
            self.entries = LinkedHashMap::new();
        }
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }
}

struct Task {
    generation: u64,
    complete: bool,
    status: Status,
    round: u64,
    last: Instant,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct Key {
    generation: u64,
    id: [u8; 20],
    ip: IpAddr,
    port: u16,
}

struct Progress {
    uploaded: u64,
    samples: u32,
    wait: u64,
    round: u64,
    speed: u64,
    last_active: Instant,
}

// 同一任务的所有 peer 共用实际上传增量上限。速度只用于分摊，不能代表字节计数。
struct Budget {
    generation: u64,
    bytes: u64,
    speed_sum: u128,
    millis: u64,
    piece: u64,
    pieces: u64,
}

impl Budget {
    fn credit(&self, speed: u64, previous: u64) -> u64 {
        if self.speed_sum == 0 {
            return 0;
        }
        let rate = speed.min(previous);
        let share = (u128::from(self.bytes) * u128::from(rate) / self.speed_sum) as u64;
        share.min(rate.saturating_mul(self.millis) / 1000)
    }
}

#[derive(Default)]
pub struct Policy {
    states: LinkedHashMap<Key, Progress>,
    tasks: LinkedHashMap<String, Task>,
    generation: u64,
    round: u64,
}

impl Policy {
    pub fn len(&self) -> usize {
        self.states.len()
    }

    // 同一 IP 可以跨任务出现。写入成功就清除全部旧证据，即使 timeout 比扫描间隔短。
    pub fn confirmed(&mut self, blocked: &Blocked) {
        if blocked.len() > 0 {
            self.states.retain(|key, _| !blocked.contains(key.ip));
        }
    }

    // tellActive 有效时，已经离开的 gid 不能因别的任务报错而保留会话。
    pub fn retain_active(&mut self, gids: &HashSet<&str>) {
        self.tasks.retain(|gid, _| gids.contains(gid.as_str()));
    }

    pub fn mark_incomplete(&mut self, gid: &str) {
        if let Some(task) = self.tasks.get_mut(gid) {
            task.complete = false;
        }
    }

    pub fn has_result(&self) -> bool {
        self.tasks.values().any(|t| t.round == self.round)
    }

    pub fn finish(&mut self, complete: bool) {
        let now = Instant::now();
        // 只有结果不确定的任务才保留缺失 Peer。部分失败不能让已确认离线的
        // Peer 在重连后继承旧证据。正常完整轮次不需要额外分配。
        let pending = (!complete && !self.states.is_empty()).then(|| {
            self.tasks
                .values()
                .filter(|t| t.round != self.round || !t.complete)
                .map(|t| t.generation)
                .collect::<HashSet<_>>()
        });
        self.states.retain(|key, s| {
            (s.round == self.round
                || pending
                    .as_ref()
                    .is_some_and(|p| p.contains(&key.generation)))
                && now.saturating_duration_since(s.last_active) < STALE
        });
        self.tasks.retain(|_, t| {
            (!complete || t.round == self.round) && now.saturating_duration_since(t.last) < STALE
        });
        // hashlink 会保留空闲节点。大任务结束后主动归还高水位分配。
        if self.states.is_empty() && self.states.capacity() > 4096 {
            self.states = LinkedHashMap::new();
        }
        if self.tasks.is_empty() && self.tasks.capacity() > 1024 {
            self.tasks = LinkedHashMap::new();
        }
        self.round = self.round.wrapping_add(1);
    }

    fn budget(&mut self, gid: &str, status: Status, now: Instant, interval: Duration) -> Budget {
        let mut budget = Budget {
            generation: 0,
            bytes: 0,
            speed_sum: 0,
            millis: 0,
            piece: status.piece_length.unwrap_or(0),
            pieces: status.num_pieces.unwrap_or(0),
        };
        if let Some(task) = self.tasks.get_mut(gid)
            && now.saturating_duration_since(task.last) < STALE
            && task.status.info_hash == status.info_hash
            && task.status.piece_length == status.piece_length
            && task.status.num_pieces == status.num_pieces
            && let Some(delta) = status
                .upload_length
                .zip(task.status.upload_length)
                .and_then(|(new, old)| new.checked_sub(old))
        {
            let gap = now.saturating_duration_since(task.last);
            if task.round.wrapping_add(1) == self.round && gap <= interval * 2 {
                budget.bytes = delta;
                budget.millis = gap.min(interval).min(WINDOW).as_millis() as u64;
            }
            budget.generation = task.generation;
        } else {
            self.generation = self.generation.wrapping_add(1);
            budget.generation = self.generation;
        }
        self.tasks.insert(
            gid.to_owned(),
            Task {
                complete: true,
                generation: budget.generation,
                status,
                round: self.round,
                last: now,
            },
        );
        if self.tasks.len() > MAX_TASKS {
            self.tasks.pop_front();
        }
        budget
    }

    pub fn evaluate(
        &mut self,
        scan: &mut Scan<'_>,
        gid: &str,
        status: Status,
        peers: &[Peer<'_>],
        now: Instant,
    ) {
        let mut budget = self.budget(gid, status, now, scan.config.interval);
        budget.speed_sum = peers
            .iter()
            .filter_map(|p| p.upload_speed)
            .map(u128::from)
            .sum();
        for peer in peers {
            let ip = peer.ip.to_canonical();
            if !eligible(ip, scan.ipv6)
                || scan.blocked.contains(ip)
                || scan.queue.queued.contains(&ip)
            {
                continue;
            }
            let Some(id) = peer_id::decode(&peer.peer_id) else {
                continue;
            };
            // 握手完成前可能有全零 ID。只接受确实传输过数据或合法的非零 bitfield。
            if id == [0; 20]
                && peer.upload_speed.unwrap_or(0) == 0
                && peer.download_speed.unwrap_or(0) == 0
                && !(peer.bitfield.len() as u64 == budget.pieces.div_ceil(8) * 2
                    && peer.bitfield.bytes().all(|b| b.is_ascii_hexdigit())
                    && peer.bitfield.bytes().any(|b| b != b'0'))
            {
                continue;
            }
            let client = peer_id::classify(&id);
            let key = Key {
                ip,
                id,
                generation: budget.generation,
                port: peer.port.and_then(|p| p.try_into().ok()).unwrap_or(0),
            };
            let direct = client.matches(&scan.config.block);
            if !direct
                && (!client.matches(&scan.config.monitor)
                    || !self.suspect(scan.config, key, &budget, peer, now))
            {
                continue;
            }
            // 等写入成功后再由 confirmed 清理，避免短暂故障丢掉数分钟的证据。
            if scan.queue.bans.len() < MAX_PEER_STATE {
                scan.queue.queued.insert(ip);
                scan.queue.bans.push(Ban { ip, id, direct });
            }
        }
    }

    fn suspect(
        &mut self,
        config: &Config,
        key: Key,
        budget: &Budget,
        peer: &Peer<'_>,
        now: Instant,
    ) -> bool {
        if budget.piece == 0
            || budget.pieces == 0
            || !matches!(peer.seeder.as_ref(), "" | "false")
            || peer.bitfield.len() as u64 != budget.pieces.div_ceil(8) * 2
            || !peer.bitfield.bytes().all(|b| b == b'0')
            || peer.download_speed != Some(0)
        {
            self.states.remove(&key);
            return false;
        }
        let speed = match (peer.am_choking.as_ref(), peer.upload_speed) {
            ("false", Some(n)) if n > 1024 => n,
            _ => 0,
        };
        let Some(state) = self.states.get_mut(&key) else {
            // 固定顺序循环扫描超过容量的列表时，逐项 FIFO 淘汰会让所有会话永远停在首轮。
            // 优先保留活跃会话，空位在每轮 finish 后交给新到者。
            if speed > 0 && self.states.len() < MAX_PEER_STATE {
                self.states.insert(
                    key,
                    Progress {
                        uploaded: 0,
                        samples: 0,
                        wait: 0,
                        round: self.round,
                        speed,
                        last_active: now,
                    },
                );
            }
            return false;
        };
        if state.round == self.round {
            return false;
        }
        if now.saturating_duration_since(state.last_active) >= STALE {
            self.states.remove(&key);
            return false;
        }
        let credit = if state.round.wrapping_add(1) == self.round {
            budget.credit(speed, state.speed)
        } else {
            0
        };
        state.round = self.round;
        state.speed = speed;
        if speed > 0 {
            state.last_active = now;
        }
        if credit > 0 {
            state.samples = state.samples.saturating_add(1);
            state.uploaded = state.uploaded.saturating_add(credit);
        }
        if state.uploaded <= budget.piece.saturating_mul(config.pieces) || state.samples < 2 {
            return false;
        }
        // choke 期间观察 HAVE。若持续超过两倍阈值且已有 3 个独立增量，
        // 不必等到再分配上传槽位才处理；较弱的证据必须等待新的上传。
        state.wait = state.wait.saturating_add(1);
        let strong = peer.am_choking == "true"
            && state.samples >= 3
            && state.uploaded > budget.piece.saturating_mul(config.pieces).saturating_mul(2);
        state.wait > config.wait && (credit > 0 || strong)
    }
}

pub struct Scan<'a> {
    pub config: &'a Config,
    pub ipv6: bool,
    pub blocked: &'a Blocked,
    pub queue: Queue,
}

#[cfg(test)]
mod tests;
