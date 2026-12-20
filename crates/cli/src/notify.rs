//! Optional Telegram message when the instance is caught or the catcher has to stop.
//!
//! Best effort: a failed message never changes the outcome. Error text is kept generic on
//! purpose, because the request URL contains the bot token.

use std::time::Duration;

use crate::settings::Telegram;

/// Send `text` to the configured chat. Does nothing without a configuration.
pub fn send(telegram: Option<&Telegram>, text: &str) {
    let Some(telegram) = telegram else {
        return;
    };
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(15)))
        .build()
        .into();
    let url = format!(
        "https://api.telegram.org/bot{}/sendMessage",
        telegram.bot_token
    );
    let sent = agent
        .post(&url)
        .send_form([
            ("chat_id", telegram.chat_id.as_str()),
            ("text", text),
            ("disable_web_page_preview", "true"),
        ])
        .is_ok_and(|response| response.status().is_success());
    if !sent {
        eprintln!(
            "warning: Telegram message not sent (check TELEGRAM_BOT_TOKEN and TELEGRAM_CHAT_ID)"
        );
    }
}
