use std::time::{Duration, UNIX_EPOCH};

use super::*;

#[test]
fn sizes_use_binary_units() {
    assert_eq!(format_size(0), "0 B");
    assert_eq!(format_size(1023), "1023 B");
    assert_eq!(format_size(1024), "1.0 KiB");
    assert_eq!(format_size(1536 * 1024), "1.5 MiB");
    assert_eq!(format_size(u64::MAX), "16777216.0 TiB");
}

#[test]
fn times_are_in_the_given_time_zone() {
    let at = |secs| UNIX_EPOCH + Duration::from_secs(secs);
    let madrid = TimeZone::posix("CET-1CEST,M3.5.0,M10.5.0/3").unwrap();
    let format = |secs| format_in(at(secs), madrid.clone(), "%Y-%m-%d %H:%M:%S");
    assert_eq!(format(0), "1970-01-01 01:00:00");
    // In summer, and a date that is already the next one there.
    assert_eq!(format(1_720_000_000), "2024-07-03 11:46:40");
    assert_eq!(format(1_798_758_000), "2027-01-01 00:00:00");
}
