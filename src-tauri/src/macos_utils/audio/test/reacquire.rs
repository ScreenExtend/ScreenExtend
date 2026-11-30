use std::time::Duration;

use crate::macos_utils::audio::{
    after_reacquire_failure, tier_retry_delay, Recovery, REACQUIRE_ATTEMPTS,
};

#[test]
fn a_failed_reacquire_backs_off_then_moves_to_the_next_tier() {
    assert_eq!(
        after_reacquire_failure(1),
        Recovery::Retry(Duration::from_millis(250))
    );
    assert_eq!(
        after_reacquire_failure(2),
        Recovery::Retry(Duration::from_millis(500))
    );
    assert_eq!(
        after_reacquire_failure(3),
        Recovery::Retry(Duration::from_secs(1))
    );
    assert_eq!(
        after_reacquire_failure(REACQUIRE_ATTEMPTS),
        Recovery::RerunTiers
    );
    assert_eq!(after_reacquire_failure(u32::MAX), Recovery::RerunTiers);
}

#[test]
fn rerunning_the_tier_list_backs_off_to_thirty_seconds() {
    assert_eq!(tier_retry_delay(1), Duration::from_secs(1));
    assert_eq!(tier_retry_delay(2), Duration::from_secs(2));
    assert_eq!(tier_retry_delay(5), Duration::from_secs(16));
    assert_eq!(tier_retry_delay(6), Duration::from_secs(30));
    assert_eq!(tier_retry_delay(u32::MAX), Duration::from_secs(30));
}
