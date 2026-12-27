use std::path::PathBuf;
use std::time::Duration;

#[derive(Clone, Debug)]
pub struct AppConfig {
    pub target: Option<String>,
    pub password: Option<String>,
    pub max_password_attempts: u32,
    pub password_cooldown: Duration,
    pub trust_proxy: bool,
    pub root_dir: PathBuf,
    pub hostname: String,
    pub allow_insecure_tls: bool,
    pub disable_ui: bool,
}
