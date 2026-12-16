use super::*;

const MB: u64 = 1_000_000;

fn cards(figures: &[(&str, u64)]) -> HashMap<String, u64> {
    (figures.iter())
        .map(|(name, sent)| ((*name).to_string(), *sent))
        .collect()
}

#[test]
fn the_speed_is_that_of_the_busiest_card_since_the_upload_started() {
    let start = Instant::now();
    let after = |seconds| start + Duration::from_secs(seconds);
    let mut uplink = Uplink::default();
    let before = cards(&[("eth0", 900 * MB), ("tun0", 50 * MB)]);
    assert_eq!(uplink.observe(start, 30 * MB, before), None);
    let early = cards(&[("eth0", 900 * MB + 1), ("tun0", 50 * MB)]);
    assert_eq!(uplink.observe(after(4), 30 * MB, early), None);
    // A card that appeared meanwhile has no start to count from.
    let later = cards(&[("eth0", 901 * MB), ("tun0", 50 * MB + 9), ("new", 70 * MB)]);
    assert_eq!(
        uplink.observe(after(10), 30 * MB, later),
        Some(Speed::new(100_000, 29 * MB))
    );
}

#[test]
fn another_upload_is_measured_from_its_own_start() {
    let start = Instant::now();
    let after = |seconds| start + Duration::from_secs(seconds);
    let mut uplink = Uplink::default();
    uplink.observe(start, 30 * MB, cards(&[("eth0", 0)]));
    let sent = || cards(&[("eth0", 20 * MB)]);
    assert_eq!(uplink.observe(after(60), 0, sent()), None);
    assert_eq!(uplink.observe(after(61), 30 * MB, sent()), None);
    assert_eq!(
        uplink.observe(after(71), 30 * MB, sent()),
        Some(Speed::new(0, 30 * MB))
    );
}

#[test]
fn an_upload_that_only_waits_for_the_server_has_no_speed() {
    let start = Instant::now();
    let mut uplink = Uplink::default();
    uplink.observe(start, 30 * MB, cards(&[("eth0", 0)]));
    let sent = cards(&[("eth0", 31 * MB)]);
    let later = start + Duration::from_secs(600);
    assert_eq!(uplink.observe(later, 30 * MB, sent), None);
    // Nor has one on a system that tells no figures.
    uplink.observe(start, 10 * MB, HashMap::new());
    assert_eq!(uplink.observe(later, 10 * MB, HashMap::new()), None);
}

#[test]
fn only_a_slow_upload_with_time_to_go_is_slow() {
    assert!(Speed::new(50_000, 30 * MB).is_slow());
    assert!(Speed::new(0, 1).is_slow());
    assert!(!Speed::new(50_000, 100_000).is_slow());
    assert!(!Speed::new(1_000_000, 4_000 * MB).is_slow());
}
