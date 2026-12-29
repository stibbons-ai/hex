pub(super) const APP_TOKEN: &str = "xapp-SENTINEL-app-3c1f";
pub(super) const BOT_TOKEN: &str = "xoxb-SENTINEL-bot-77d0";
pub(super) const API_KEY: &str = "sk-ant-SENTINEL-key-91be";
pub(super) const TEAM: &str = "T0TEAM";
pub(super) const USER: &str = "U0DANIEL";
pub(super) const DM: &str = "D0MAIN";
pub(super) const MODEL: &str = "claude-verification";
pub(super) const TOKENS: [(&str, &str); 3] = [
    ("HEX_SLACK_APP_TOKEN", APP_TOKEN),
    ("HEX_SLACK_BOT_TOKEN", BOT_TOKEN),
    ("HEX_ANTHROPIC_API_KEY", API_KEY),
];

pub(super) fn settings(http_port: u16) -> String {
    format!(
        r#"
[slack]
team = "{TEAM}"
allowed_users = ["{USER}"]
main_channel = "{DM}"
api_base = "http://127.0.0.1:{http_port}/api"

[model]
provider = "anthropic"
name = "{MODEL}"
max_tokens = 256
api_base = "http://127.0.0.1:{http_port}"
"#
    )
}
