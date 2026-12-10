use std::{
    future::Future,
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

use chrono::{DateTime, Local, TimeDelta};
use reqwest::Client;
use serde::Deserialize;
use tauri::Manager;

use crate::commands::emit_snapshot;
use crate::state::{persist_state, today_string, AppHandle, AppState, PersistentState, Quote};

const ONLINE_QUOTE_ENDPOINT: &str = "https://v1.hitokoto.cn/?encode=json";

#[derive(Debug, Deserialize)]
pub struct HitokotoResponse {
    pub hitokoto: String,
    pub from: Option<String>,
    pub from_who: Option<String>,
}

pub fn local_quote_seed() -> usize {
    today_string()
        .bytes()
        .fold(0usize, |acc, b| acc.wrapping_mul(31).wrapping_add(b as usize))
}

pub fn local_quotes() -> &'static [(&'static str, &'static str)] {
    &[
        ("先完成最重要的一件事，剩下的噪音会自己退后。", "Focus Lock"),
        ("专注不是压榨自己，而是替注意力清场。", "Focus Lock"),
        ("屏幕之外的几分钟休息，会换回来更长的稳定输出。", "Focus Lock"),
        ("不要把休息当中断，它是下一段专注的准备动作。", "Focus Lock"),
        ("今天真正重要的事情，通常不会超过三件。", "Focus Lock"),
        ("把目光从像素里拔出来，身体才会跟上你的节奏。", "Focus Lock"),
        ("好的节奏不是一直冲刺，而是知道什么时候停下来。", "Focus Lock"),
    ]
}

pub fn local_quote_for_seed(seed: usize) -> Quote {
    let quotes = local_quotes();
    let (text, author) = quotes[seed % quotes.len()];
    Quote {
        text: text.to_string(),
        author: Some(author.to_string()),
        source: "local".to_string(),
        fetched_at: None,
    }
}

pub fn current_quote(persistent: &PersistentState) -> Quote {
    if persistent.settings.enable_online_quote {
        if let Some(quote) = persistent
            .quote_cache
            .as_ref()
            .filter(|quote| !quote.text.trim().is_empty())
        {
            return quote.clone();
        }
    }
    local_quote_for_seed(local_quote_seed())
}

pub fn is_quote_cache_fresh(quote: &Quote, now: DateTime<Local>) -> bool {
    if quote.text.trim().is_empty() {
        return false;
    }
    let Some(timestamp) = quote.fetched_at.as_deref() else {
        return false;
    };
    let Ok(fetched) = DateTime::parse_from_rfc3339(timestamp) else {
        return false;
    };
    let age = now.signed_duration_since(fetched);
    age >= TimeDelta::zero() && age.num_hours() < 24
}

pub fn extract_hitokoto_author(from_who: Option<String>, from: Option<String>) -> Option<String> {
    from_who
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| from.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()))
}

pub async fn run_coalesced_refresh<F, Fut>(
    lock: &tauri::async_runtime::Mutex<()>,
    pending: &AtomicBool,
    mut work: F,
) where
    F: FnMut() -> Fut,
    Fut: Future<Output = ()>,
{
    pending.store(true, Ordering::Release);
    loop {
        let Ok(guard) = lock.try_lock() else {
            return;
        };
        while pending.swap(false, Ordering::AcqRel) {
            work().await;
        }
        drop(guard);
        if !pending.load(Ordering::Acquire) {
            return;
        }
    }
}

pub async fn refresh_online_quote(app: AppHandle) {
    let state = app.state::<AppState>();
    run_coalesced_refresh(&state.quote_refresh, &state.quote_refresh_pending, || {
        refresh_online_quote_once(&app)
    })
    .await;
}

async fn refresh_online_quote_once(app: &AppHandle) {
    let state = app.state::<AppState>();
    {
        let persistent = state.persistent.lock().unwrap();
        let now = Local::now();
        let cache_fresh = persistent
            .quote_cache
            .as_ref()
            .is_some_and(|quote| is_quote_cache_fresh(quote, now));
        if !persistent.settings.enable_online_quote || cache_fresh {
            return;
        }
    }

    let Some(client) = state.quote_client.get_or_init(|| {
        Client::builder().timeout(Duration::from_secs(3)).build().ok()
    }) else {
        return;
    };

    let response = match client.get(ONLINE_QUOTE_ENDPOINT).send().await {
        Ok(response) if response.status().is_success() => response,
        _ => return,
    };

    let payload = match response.json::<HitokotoResponse>().await {
        Ok(payload) if !payload.hitokoto.trim().is_empty() => payload,
        _ => return,
    };

    let quote = Quote {
        text: payload.hitokoto,
        author: extract_hitokoto_author(payload.from_who, payload.from),
        source: "online".to_string(),
        fetched_at: Some(Local::now().to_rfc3339()),
    };

    {
        let mut persistent = state.persistent.lock().unwrap();
        if !persistent.settings.enable_online_quote {
            return;
        }
        persistent.quote_cache = Some(quote.clone());
        let _ = persist_state(app, &persistent);
        let mut runtime = state.runtime.lock().unwrap();
        runtime.current_quote = quote;
    }
    emit_snapshot(app);
}
