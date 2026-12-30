use super::*;
use serde_json::json;

struct Replay {
    config: Config,
    policy: Policy,
    start: Instant,
    ips: Blocked,
}

fn peer() -> Peer<'static> {
    serde_json::from_str(r#"{"ip":"198.51.100.1","port":"0","peerId":"%2DZZ1234%2D123456789012",
        "uploadSpeed":"2048","downloadSpeed":"0","bitfield":"00","amChoking":"false","seeder":"false"}"#).unwrap()
}

fn status(total: u64) -> Status {
    Status {
        piece_length: Some(10240),
        num_pieces: Some(8),
        upload_length: Some(total),
        info_hash: "a".into(),
    }
}

impl Replay {
    fn new() -> Self {
        Self {
            config: Config::default(),
            policy: Policy::default(),
            start: Instant::now(),
            ips: Blocked::default(),
        }
    }
    fn frame(&mut self, gid: &str, status: Status, peers: &[Peer<'_>]) -> Vec<Ban> {
        let mut scan = Scan {
            config: &self.config,
            ipv6: self.config.ipv6,
            blocked: &self.ips,
            queue: Queue::default(),
        };
        self.policy
            .evaluate(&mut scan, gid, status, peers, self.start);
        self.policy.finish(true);
        self.start += self.config.interval;
        scan.queue.bans
    }
    fn step(&mut self, total: u64, p: Peer<'_>) -> bool {
        !self.frame("g", status(total), &[p]).is_empty()
    }
    fn bytes(&self) -> u64 {
        self.policy.states.values().map(|s| s.uploaded).sum()
    }
}

#[test]
fn protected_ranges_include_mapped_but_not_carrier_nat() {
    for ip in [
        "127.99.1.1",
        "10.0.0.1",
        "172.16.0.1",
        "172.31.255.255",
        "192.168.1.1",
        "169.254.0.1",
        "::1",
        "fc01::1",
        "fdff::1",
        "fe80::a",
        "febf::1",
        "::ffff:10.0.0.1",
        "::ffff:c0a8:202",
        "::ffff:127.1.2.3",
        "::",
        "0.0.0.0",
        "255.255.255.255",
        "224.0.0.1",
        "ff02::1",
    ] {
        assert!(!eligible(ip.parse().unwrap(), true), "{ip}");
    }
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
fn slow_client_burst_can_never_spend_more_than_total() {
    let mut r = Replay::new();
    for n in 0..=80 {
        let mut p = peer();
        p.upload_speed = Some(if n % 4 == 0 { 98_304_000 } else { 11500 });
        let total = n * 51_200;
        let mut s = status(total);
        s.piece_length = Some(4 * 1024 * 1024);
        assert!(r.frame("a", s, &[p]).is_empty());
        assert!(r.bytes() <= total);
    }
    let mut p = peer();
    p.bitfield = "80".into();
    r.step(4_194_304, p);
    assert_eq!(r.policy.len(), 0);
}

#[test]
fn shared_upload_budget_and_single_spike() {
    let mut r = Replay::new();
    for n in 0..4 {
        let mut second = peer();
        second.ip = "198.51.100.2".parse().unwrap();
        if n == 1 {
            second.upload_speed = Some(90_000_000);
        }
        let total = n * 16384;
        assert!(r.frame("a", status(total), &[peer(), second]).is_empty());
        assert!(r.bytes() <= total);
        assert!(r.policy.states.values().all(|s| s.uploaded <= 10240 * n));
    }
}

#[test]
fn strict_piece_threshold_pause_reentry_and_new_evidence() {
    let mut r = Replay::new();
    for i in 0..=6 {
        assert!(!r.step(i * 10240, peer()));
        assert_eq!(
            r.policy.states.values().next().unwrap().wait,
            u64::from(i == 6)
        );
    }
    for _ in 0..12 {
        let mut p = peer();
        p.am_choking = "true".into();
        p.upload_speed = Some(32 * 1024 * 1024);
        assert!(!r.step(999999, p));
    }
    assert_eq!(r.bytes(), 6 * 10240);
    assert!(!r.step(1100000, peer()));
    assert!(r.step(1200000, peer()));
    // 写入失败时只有新的证据可再次触发。写入已确认时不重复。
    assert!(!r.step(1200000, peer()));
    assert!(r.step(1300000, peer()));
    r.ips.remember(peer().ip, 3600);
    assert!(!r.step(1400000, peer()));
    assert_eq!(r.policy.len(), 0);
}

#[test]
fn missing_samples_neither_reset_nor_invent_traffic() {
    let mut r = Replay::new();
    r.step(0, peer());
    r.step(10240, peer());
    assert_eq!(r.bytes(), 10240);
    r.policy.finish(false);
    r.start += Duration::from_secs(20);
    r.step(999999, peer());
    assert_eq!(r.bytes(), 10240);
    r.step(1010239, peer());
    assert_eq!(r.bytes(), 20480);
    r.start += STALE;
    assert!(!r.step(1042000, peer()));
    assert_eq!(r.bytes(), 0);
}

#[test]
fn task_replacement_disconnect_counter_reset_or_identity_change_start_fresh() {
    for mode in 0..9 {
        let mut r = Replay::new();
        r.step(0, peer());
        r.step(10240, peer());
        let mut s = status(20480);
        let mut p = peer();
        let mut gid = "g";
        match mode {
            0 => gid = "other",
            1 => s.info_hash = "new".into(),
            2 => s.piece_length = Some(512),
            3 => s.num_pieces = Some(4),
            4 => s.upload_length = Some(0),
            5 => p.ip = "198.51.100.2".parse().unwrap(),
            6 => p.peer_id = "-ZZ1234-123456789013".into(),
            7 => p.port = Some(7000),
            _ => {
                r.frame("g", status(20480), &[]);
            }
        }
        assert!(r.frame(gid, s, &[p]).is_empty());
        assert_eq!(r.bytes(), 0, "mode={mode}");
    }
}

#[test]
fn progress_and_unreliable_records_cannot_trigger() {
    for mode in 0..11 {
        let mut r = Replay::new();
        for n in 0..30 {
            let mut s = status(n * 10240);
            let mut p = peer();
            match mode {
                0 => s.piece_length = None,
                1 => s.upload_length = None,
                2 => p.bitfield = "80".into(),
                3 => p.bitfield = "".into(),
                4 => p.bitfield = "0z".into(),
                5 => p.seeder = "true".into(),
                6 => p.download_speed = None,
                7 => p.download_speed = Some(1),
                8 => p.peer_id = "-qB1234-123456789012".into(),
                9 => p.upload_speed = Some(1024),
                _ => p.am_choking = "".into(),
            }
            assert!(r.frame("g", s, &[p]).is_empty(), "{mode}");
        }
        assert_eq!(r.bytes(), 0);
    }
}

#[test]
fn handshake_unknown_and_zero_id_with_data() {
    let mut r = Replay::new();
    r.config.block.push("uNkNoWn".into());
    for id in ["".into(), "unknown".into(), "%00".repeat(20)] {
        let mut p = peer();
        p.peer_id = id.into();
        p.upload_speed = Some(0);
        assert!(!r.step(0, p));
    }
    let mut p = peer();
    p.peer_id = "%00".repeat(20).into();
    assert!(r.step(10240, p));
    let mut r = Replay::new();
    for n in 0..=16 {
        let mut p = peer();
        p.peer_id = "%00".repeat(20).into();
        assert_eq!(r.step(n * 10240, p), n == 16);
    }
}

#[test]
fn duplicate_ip_and_mapped_ip_are_one_ban() {
    let mut r = Replay::new();
    let mut direct = peer();
    direct.peer_id = "-XL1234-123456789012".into();
    let mut mapped = peer();
    mapped.peer_id = "-BN1234-123456789012".into();
    mapped.ip = "::ffff:198.51.100.1".parse().unwrap();
    let bans = r.frame("a", status(0), &[mapped, direct]);
    assert_eq!(bans.len(), 1);
    assert_eq!(bans[0].ip, peer().ip);
}

#[test]
fn bad_rpc_numbers_are_not_valid_zeroes() {
    for value in [
        json!("NaN"),
        json!("1234.0"),
        json!(null),
        json!(-1),
        json!(true),
        json!(""),
    ] {
        let payload =
            json!({"ip":"198.51.100.1","peerId":"-ZZ1234-123456789012","downloadSpeed":value})
                .to_string();
        let p: Peer = serde_json::from_str(&payload).unwrap();
        assert_eq!(p.download_speed, None);
    }
}

#[test]
fn capacity_pressure_preserves_active_sessions() {
    let mut r = Replay::new();
    let mut rows = Vec::new();
    for i in 0..=MAX_PEER_STATE {
        let mut p = peer();
        p.ip = IpAddr::from([198, 18, (i >> 8) as u8, i as u8]);
        rows.push(p);
    }
    for i in 0..=2 {
        assert!(
            r.frame("a", status(i * 10240 * rows.len() as u64), &rows)
                .is_empty()
        );
        assert_eq!(r.policy.len(), MAX_PEER_STATE);
        assert_eq!(r.bytes(), i * 10240 * MAX_PEER_STATE as u64);
    }
    r.frame("a", status(0), &[]);
    assert_eq!(r.policy.len(), 0);
}

#[test]
fn blocked_capacity_expiration_and_refresh() {
    let mut b = Blocked::default();
    let ip = |i: u32| IpAddr::from(i.to_be_bytes());
    for i in 0..=MAX_BLOCKED_IPS as u32 {
        b.remember(ip(i), 3600);
    }
    assert!(!b.contains(ip(0)));
    assert_eq!(b.len(), MAX_BLOCKED_IPS);
    b.remember(ip(1), 0);
    b.remember(ip(2), 0);
    b.remember(ip(2), 60);
    b.prune();
    assert_eq!(b.len(), MAX_BLOCKED_IPS - 1);
    assert!(b.contains(ip(2)));
}

#[test]
fn strong_evidence_survives_a_choke_until_observation_ends() {
    let mut r = Replay::new();
    for n in 0..=3 {
        let mut p = peer();
        p.upload_speed = Some(10000);
        assert!(!r.step(50000 * n, p));
    }
    // 第 2、3 个有效增量已贡献两轮观察，余下 9 轮均为 choke。
    for i in 1..=9 {
        let mut p = peer();
        p.upload_speed = Some(0);
        p.am_choking = "true".into();
        assert_eq!(r.step(150000, p), i == 9);
        assert_eq!(r.bytes(), 150000);
    }
}

#[test]
fn confirmed_short_ban_never_reuses_old_evidence() {
    let mut r = Replay::new();
    for i in 0..=16 {
        assert_eq!(r.step(i * 10240, peer()), i == 16);
    }
    r.ips.remember(peer().ip, 1);
    r.policy.confirmed(&r.ips);
    r.ips.remember(peer().ip, 0);
    assert!(!r.step(17 * 10240, peer()));
    assert_eq!(r.bytes(), 0);
}

#[test]
fn missing_peers_are_cleaned_per_task_during_partial_failures() {
    let mut r = Replay::new();
    let mut scan = Scan {
        config: &r.config,
        ipv6: true,
        blocked: &r.ips,
        queue: Queue::default(),
    };
    for gid in ["empty", "failed", "malformed", "disappeared"] {
        r.policy
            .evaluate(&mut scan, gid, status(0), &[peer()], r.start);
    }
    r.policy.finish(true);
    assert_eq!(r.policy.len(), 4);
    assert!(!r.policy.has_result());
    r.policy
        .retain_active(&HashSet::from(["empty", "failed", "malformed"]));
    r.policy.evaluate(
        &mut scan,
        "empty",
        status(10240),
        &[],
        r.start + r.config.interval,
    );
    r.policy.evaluate(
        &mut scan,
        "malformed",
        status(10240),
        &[],
        r.start + r.config.interval,
    );
    r.policy.mark_incomplete("malformed");
    assert!(r.policy.has_result());
    r.policy.finish(false);
    assert_eq!(r.policy.len(), 2);
    for gid in ["failed", "malformed"] {
        let generation = r.policy.tasks.get(gid).unwrap().generation;
        assert!(r.policy.states.keys().any(|k| k.generation == generation));
    }
}
