/*
 * Administrative authentication, setup wizard, and session lifecycle.
 * Owned by: crates/admin
 * Key deps: axum, axiom-core, axiom-metadata, axiom-cache, axiom-metrics
 */

pub mod login;
pub mod session;
pub mod setup;
pub mod trusted_device;

pub use login::login_handler;
pub use session::{get_me_handler, logout_handler};
pub use setup::{setup_account, setup_begin, setup_complete};
pub use trusted_device::{
    ACCOUNT_LOCKOUT_WINDOW_SECS, LOGIN_SESSION_TTL_SECS, MAX_ACCOUNT_FAILED_ATTEMPTS,
    MAX_TRUSTED_ACCOUNT_FAILED_ATTEMPTS, SETUP_SESSION_TTL_SECS, TRUSTED_DEVICE_TTL_SECS,
};
