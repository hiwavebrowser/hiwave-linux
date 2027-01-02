//! Without a keyring nothing is saved. A test binary of its own: it points the process at a bus that is not there.
#![cfg(target_os = "linux")]

use hiwave_profile::{CookieProfile, KeySource, SecretServiceKey};
use std::sync::Arc;
use std::time::{Duration, Instant};

#[test]
fn without_a_keyring_no_file_is_made() {
    std::env::set_var("DBUS_SESSION_BUS_ADDRESS", "unix:path=/nonexistent/bus");
    let started = Instant::now();
    assert!(SecretServiceKey.key().is_err());
    assert!(started.elapsed() < Duration::from_secs(10), "the app would wait {:?}", started.elapsed());
    let dir = tempfile::tempdir().expect("a directory");
    let profile = dir.path().join("profile");
    let jar = Arc::new(rustkit_http::CookieJar::new());
    assert!(CookieProfile::attach(&jar, &profile, &SecretServiceKey).is_none());
    assert!(!profile.join("cookies.sqlite").exists());
}
