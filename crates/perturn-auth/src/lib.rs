//! Configuration, paths, Perturn `remote.json` interoperability, native OS credential
//! storage, browser/setup-token onboarding, fail-closed policy, and single-use key rotation.

pub mod client;
pub mod config;
pub mod dpapi;
pub mod lock;
pub mod paths;
pub mod remote;
pub mod store;
pub mod trust;

pub use client::{
    AuthError, CONTEXT_TOKEN_RENEW_AHEAD_MS, DEFAULT_TEAM_URL, DeviceAuthorization,
    DirectProvidersPolicy, IssuedCredential, McpAuthKind, PolicySource, REFRESH_LOCK_WAIT,
    RefreshedCredential, SetupInfo, authorize_device, build_http_client, current_signin_os,
    exchange_setup_token, fetch_harness_policy, fetch_setup_info, logout_local, mint_context_token,
    open_browser, openable_url, parse_harness_policy, persist_issued_credential,
    poll_authorization, refresh_credential_locked, resolve_refresh_token, resolve_valid_credential,
    scrub_secrets,
};
pub use config::{
    ApprovalPolicy, Config, ConfigError, CustomRedactRule, LocalDlpConfig, PermissionRules,
    ProviderConfig, builtin_providers,
};
pub use lock::{FileLockGuard, LockError};
pub use paths::{PERTURN_HOME_ENV, PerturnPaths, ROUTER_HOME_ENV};
pub use remote::{CredentialStoreKind, REFRESH_AHEAD_MS, RemoteConnectChoices, RemoteRouter};
pub use store::{
    MemorySecretStore, OsSecretStore, SERVICE_NAME, SecretSlot, SecretStore, ensure_private_dir,
    write_private_atomic,
};
pub use trust::{
    TrustedWorkspaceRecord, WorkspaceTrustStatus, WorkspaceTrustStore,
    compute_workspace_config_digest,
};
