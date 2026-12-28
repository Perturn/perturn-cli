//! Directory resolution for Perturn (`~/.perturn/` by default, overridable via `PERTURN_HOME`)
//! and the shared Perturn router home (`~/.auto-model-router/` or `AUTO_MODEL_ROUTER_HOME`).

use std::env;
use std::path::{Path, PathBuf};

use directories::BaseDirs;

/// Environment variable that overrides `~/.perturn/`.
pub const PERTURN_HOME_ENV: &str = "PERTURN_HOME";

/// Environment variable that overrides `~/.auto-model-router/`.
pub const ROUTER_HOME_ENV: &str = "AUTO_MODEL_ROUTER_HOME";

/// Canonical file paths owned by `perturn-cli`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PerturnPaths {
    pub home_dir: PathBuf,
    pub router_home_dir: PathBuf,
}

impl PerturnPaths {
    /// Resolves paths from the current process environment and user home directory.
    pub fn discover() -> Self {
        let user_home = BaseDirs::new()
            .map(|d| d.home_dir().to_path_buf())
            .or_else(|| env::var_os("HOME").map(PathBuf::from))
            .or_else(|| env::var_os("USERPROFILE").map(PathBuf::from))
            .unwrap_or_else(|| PathBuf::from("."));

        Self::from_env_and_home(
            env::var(PERTURN_HOME_ENV).ok().as_deref(),
            env::var(ROUTER_HOME_ENV).ok().as_deref(),
            &user_home,
        )
    }

    /// Pure resolver for deterministic testing.
    pub fn from_env_and_home(
        perturn_home_override: Option<&str>,
        router_home_override: Option<&str>,
        user_home: &Path,
    ) -> Self {
        let home_dir = perturn_home_override
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map_or_else(|| user_home.join(".perturn"), PathBuf::from);

        let router_home_dir = router_home_override
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map_or_else(|| user_home.join(".auto-model-router"), PathBuf::from);

        Self {
            home_dir,
            router_home_dir,
        }
    }

    pub fn config_file(&self) -> PathBuf {
        self.home_dir.join("config.toml")
    }

    pub fn sessions_db(&self) -> PathBuf {
        self.home_dir.join("sessions.db")
    }

    pub fn mcp_config_file(&self) -> PathBuf {
        self.home_dir.join("mcp.json")
    }

    pub fn remote_router_file(&self) -> PathBuf {
        self.router_home_dir.join("remote.json")
    }

    pub fn legacy_remote_router_file(&self) -> PathBuf {
        self.router_home_dir.join("team.json")
    }

    pub fn refresh_lock_file(&self) -> PathBuf {
        self.router_home_dir.join("refresh.lock")
    }

    /// Optional workspace-level config overlay (`<workspace>/.perturn/config.toml`).
    pub fn project_config_file(workspace: &Path) -> PathBuf {
        workspace.join(".perturn").join("config.toml")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_use_dot_perturn_under_user_home() {
        let home = PathBuf::from("/tmp/example-user");
        let paths = PerturnPaths::from_env_and_home(None, None, &home);
        assert_eq!(paths.home_dir, home.join(".perturn"));
        assert_eq!(
            paths.config_file(),
            home.join(".perturn").join("config.toml")
        );
        assert_eq!(
            paths.sessions_db(),
            home.join(".perturn").join("sessions.db")
        );
        assert_eq!(paths.router_home_dir, home.join(".auto-model-router"));
    }

    #[test]
    fn env_overrides_take_precedence() {
        let home = PathBuf::from("/tmp/example-user");
        let paths =
            PerturnPaths::from_env_and_home(Some("/custom/perturn"), Some("/custom/router"), &home);
        assert_eq!(paths.home_dir, PathBuf::from("/custom/perturn"));
        assert_eq!(paths.router_home_dir, PathBuf::from("/custom/router"));
    }
}
