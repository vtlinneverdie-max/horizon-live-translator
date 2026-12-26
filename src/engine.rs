//! Zero-dependency async translation engine for Horizon Live Translator.
//!
//! Uses only Rust `std` + system `curl` (pre-installed on Windows 10/11, macOS, Linux)
//! so the native mod builds in seconds with zero external crate or TLS conflicts.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::{
        Arc, Condvar, Mutex, OnceLock, RwLock,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

const DEFAULT_CONFIG_TOML: &str = r#"# Horizon Live Translator 設定檔
# 遊戲中按 F8：即時切換「繁體中文 / 英文原文」
# 遊戲中按 F9：重新載入此設定檔（免重啟遊戲）

enabled = true
target_lang = "zh-TW"

# 翻譯後端選擇：
# - "google_free"       : 免費免 API Key（預設，被限流時自動備援切換 MyMemory）
# - "mymemory"          : 免費免 API Key（直接使用 MyMemory）
# - "gemini"            : Google Gemini API（翻譯品質高、速度快）
# - "openai_compatible" : OpenAI / DeepSeek / Groq / OpenRouter 等相容 API
# - "deepl"             : DeepL API (Free / Pro)
provider = "google_free"

[api]
api_key = ""
base_url = "https://api.openai.com/v1/chat/completions"
model = "gemini-2.5-flash"
deepl_url = "https://api-free.deepl.com/v2/translate"

[advanced]
worker_threads = 6
min_ascii_letters = 2
"#;

#[derive(Clone, Debug)]
struct Config {
    enabled: bool,
    target_lang: String,
    provider: String,
    api_key: String,
    base_url: String,
    model: String,
    deepl_url: String,
    worker_threads: usize,
    min_ascii_letters: usize,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            enabled: true,
            target_lang: "zh-TW".to_owned(),
            provider: "google_free".to_owned(),
            api_key: String::new(),
            base_url: "https://api.openai.com/v1/chat/completions".to_owned(),
            model: "gemini-2.5-flash".to_owned(),
            deepl_url: "https://api-free.deepl.com/v2/translate".to_owned(),
            worker_threads: 6,
            min_ascii_letters: 2,
        }
    }
}

struct QueueState {
    pending: VecDeque<String>,
    in_flight: HashSet<String>,
    failed_until: HashMap<String, Instant>,
}

struct Engine {
    enabled: AtomicBool,
    config: RwLock<Config>,
    config_path: PathBuf,
    cache_path: PathBuf,
    cache: RwLock<HashMap<String, String>>,
    known_outputs: RwLock<HashSet<String>>,
    known_players: RwLock<HashSet<String>>,
    google_blocked_until: Mutex<Option<Instant>>,
    dirty: AtomicBool,
    queue: Mutex<QueueState>,
    queue_cv: Condvar,
}

static ENGINE: OnceLock<Arc<Engine>> = OnceLock::new();

pub fn init_default() {
    let game_dir = resolve_game_dir();
    ENGINE.get_or_init(|| {
        let config_dir = game_dir.join("config");
        let _ = fs::create_dir_all(&config_dir);
        let config_path = config_dir.join("translator.toml");
        let cache_path = config_dir.join("translator_cache.json");

        let cfg = load_or_create_config(&config_path);
        let mut cache_map = load_cache(&cache_path);
        seed_common_entries(&mut cache_map);

        let mut known_outputs = HashSet::with_capacity(cache_map.len());
        for v in cache_map.values() {
            known_outputs.insert(v.clone());
        }

        let workers = cfg.worker_threads.clamp(1, 8);
        let engine = Arc::new(Engine {
            enabled: AtomicBool::new(cfg.enabled),
            config: RwLock::new(cfg),
            config_path,
            cache_path,
            cache: RwLock::new(cache_map),
            known_outputs: RwLock::new(known_outputs),
            known_players: RwLock::new(HashSet::new()),
            google_blocked_until: Mutex::new(None),
            dirty: AtomicBool::new(false),
            queue: Mutex::new(QueueState {
                pending: VecDeque::new(),
                in_flight: HashSet::new(),
                failed_until: HashMap::new(),
            }),
            queue_cv: Condvar::new(),
        });

        for i in 0..workers {
            let eng = Arc::clone(&engine);
            let _ = thread::Builder::new()
                .name(format!("live-translator-{i}"))
                .spawn(move || worker_loop(eng));
        }

        {
            let eng = Arc::clone(&engine);
            let _ = thread::Builder::new()
                .name("live-translator-saver".to_owned())
                .spawn(move || cache_saver_loop(eng));
        }

        engine
    });
}

#[inline]
pub fn is_enabled() -> bool {
    ENGINE
        .get()
        .is_some_and(|e| e.enabled.load(Ordering::Relaxed))
}

pub fn toggle_enabled() -> bool {
    let Some(engine) = ENGINE.get() else {
        return false;
    };
    let prev = engine.enabled.fetch_xor(true, Ordering::Relaxed);
    !prev
}

pub fn reload_config() -> String {
    let Some(engine) = ENGINE.get() else {
        return "翻譯模組尚未初始化".to_owned();
    };
    match fs::read_to_string(&engine.config_path) {
        Ok(raw) => {
            let cfg = parse_simple_toml(&raw);
            let msg = format!("已重新載入設定 (後端: {}, 語言: {})", cfg.provider, cfg.target_lang);
            engine.enabled.store(cfg.enabled, Ordering::Relaxed);
            if let Ok(mut guard) = engine.config.write() {
                *guard = cfg;
            }
            if let Ok(mut q) = engine.queue.lock() {
                q.failed_until.clear();
            }
            msg
        }
        Err(err) => format!("讀取設定檔失敗: {err}"),
    }
}

pub fn status_summary() -> Vec<String> {
    let Some(engine) = ENGINE.get() else {
        return vec!["§c[翻譯模組] 尚未初始化".to_owned()];
    };
    let enabled = engine.enabled.load(Ordering::Relaxed);
    let cfg = engine.config.read().map(|c| c.clone()).unwrap_or_default();
    let key_state = if cfg.api_key.trim().is_empty() {
        "未設定 (免費模式)"
    } else {
        "已設定"
    };
    let cache_count = engine.cache.read().map(|c| c.len()).unwrap_or(0);
    vec![
        format!(
            "§b[翻譯模組] §f狀態: {} §7| §f後端: §e{} §7| §f模型: §e{} §7| §fKey: §a{} §7| §f快取: §f{} 筆",
            if enabled { "§a開啟" } else { "§c關閉" },
            cfg.provider,
            cfg.model,
            key_state,
            cache_count
        ),
        format!("§7設定檔: {}", engine.config_path.display()),
        "§7指令: §f/tr open §7(開設定檔) | §f/tr provider <名稱> §7| §f/tr key <金鑰> §7| §f/tr model <模型> §7| §f/tr toggle §7| §f/tr reload".to_owned(),
    ]
}

pub fn open_config_file() -> String {
    let Some(engine) = ENGINE.get() else {
        return "翻譯模組尚未初始化".to_owned();
    };
    let path = &engine.config_path;
    if !path.exists() {
        let _ = fs::write(path, DEFAULT_CONFIG_TOML);
    }
    #[cfg(windows)]
    let res = {
        let mut cmd = Command::new("cmd");
        cmd.args(["/C", "start", "", &path.to_string_lossy()]);
        cmd.creation_flags(CREATE_NO_WINDOW);
        cmd.spawn()
    };
    #[cfg(target_os = "macos")]
    let res = Command::new("open").arg(path).spawn();
    #[cfg(all(unix, not(target_os = "macos")))]
    let res = Command::new("xdg-open").arg(path).spawn();

    match res {
        Ok(_) => format!("已開啟設定檔: {}", path.display()),
        Err(err) => format!("無法開啟設定檔 ({err})，路徑: {}", path.display()),
    }
}

pub fn set_provider(name: &str) -> String {
    let normalized = name.trim().to_ascii_lowercase();
    if !matches!(
        normalized.as_str(),
        "google_free" | "mymemory" | "gemini" | "openai_compatible" | "deepl"
    ) {
        return "不支援的後端！可用值: google_free, mymemory, gemini, openai_compatible, deepl"
            .to_owned();
    }
    update_config(|cfg| cfg.provider = normalized.clone(), || {
        format!("已切換翻譯後端為 {normalized} 並存檔")
    })
}

pub fn set_model(model: &str) -> String {
    let m = model.trim().to_owned();
    if m.is_empty() {
        return "模型名稱不能為空".to_owned();
    }
    update_config(|cfg| cfg.model = m.clone(), || format!("已設定模型為 {m} 並存檔"))
}

pub fn set_api_key(key: &str) -> String {
    let k = key.trim().to_owned();
    let label = if k.is_empty() || k.eq_ignore_ascii_case("clear") {
        String::new()
    } else {
        k
    };
    let cleared = label.is_empty();
    update_config(|cfg| cfg.api_key = label.clone(), || {
        if cleared {
            "已清除 API Key 並存檔".to_owned()
        } else {
            "已儲存 API Key (僅存於本機設定檔，不會傳給伺服器)".to_owned()
        }
    })
}

pub fn set_base_url(url: &str) -> String {
    let u = url.trim().to_owned();
    if !u.starts_with("http://") && !u.starts_with("https://") {
        return "URL 必須以 http:// 或 https:// 開頭".to_owned();
    }
    update_config(|cfg| cfg.base_url = u.clone(), || format!("已設定 API 端點為 {u} 並存檔"))
}

fn update_config(edit: impl FnOnce(&mut Config), ok_msg: impl FnOnce() -> String) -> String {
    let Some(engine) = ENGINE.get() else {
        return "翻譯模組尚未初始化".to_owned();
    };
    let snapshot = {
        let Ok(mut guard) = engine.config.write() else {
            return "無法更新設定".to_owned();
        };
        edit(&mut guard);
        guard.clone()
    };
    if let Ok(mut q) = engine.queue.lock() {
        q.failed_until.clear();
    }
    if let Ok(mut g) = engine.google_blocked_until.lock() {
        *g = None;
    }
    let content = format!(
        "# Horizon Live Translator 設定檔\n\
         # 遊戲中按 F8：即時切換「繁體中文 / 英文原文」\n\
         # 遊戲中按 F9：重新載入此設定檔（免重啟遊戲）\n\
         # 遊戲中輸入 /tr 查看所有快速設定指令\n\n\
         enabled = {}\n\
         target_lang = \"{}\"\n\n\
         # 翻譯後端：google_free | mymemory | gemini | openai_compatible | deepl\n\
         provider = \"{}\"\n\n\
         [api]\n\
         api_key = \"{}\"\n\
         base_url = \"{}\"\n\
         model = \"{}\"\n\
         deepl_url = \"{}\"\n\n\
         [advanced]\n\
         worker_threads = {}\n\
         min_ascii_letters = {}\n",
        snapshot.enabled,
        snapshot.target_lang,
        snapshot.provider,
        snapshot.api_key,
        snapshot.base_url,
        snapshot.model,
        snapshot.deepl_url,
        snapshot.worker_threads,
        snapshot.min_ascii_letters
    );
    match fs::write(&engine.config_path, content) {
        Ok(()) => ok_msg(),
        Err(err) => format!("設定已在記憶體生效，但寫入檔案失敗: {err}"),
    }
}

pub fn register_player_name(name: &str) {
    let trimmed = name.trim();
    if trimmed.len() < 2 || trimmed.len() > 24 {
        return;
    }
    let Some(engine) = ENGINE.get() else {
        return;
    };
    if let Ok(mut players) = engine.known_players.write() {
        if players.len() > 4096 {
            players.clear();
        }
        players.insert(trimmed.to_ascii_lowercase());
    }
}

pub fn translate_plain(input: &str) -> Option<String> {
    let engine = ENGINE.get()?;
    if !engine.enabled.load(Ordering::Relaxed) {
        return None;
    }
    if input.contains('§') {
        translate_legacy_preserving_codes(engine, input)
    } else {
        engine.lookup_or_enqueue(input)
    }
}

fn translate_legacy_preserving_codes(engine: &Engine, input: &str) -> Option<String> {
    let mut out = String::with_capacity(input.len());
    let mut changed = false;
    let mut seg_start = 0;
    let bytes = input.as_bytes();
    let mut i = 0;

    while i < bytes.len() {
        if bytes[i] == 0xC2 && i + 1 < bytes.len() && bytes[i + 1] == 0xA7 {
            let seg = &input[seg_start..i];
            if !seg.is_empty() {
                if let Some(tr) = engine.lookup_or_enqueue(seg) {
                    out.push_str(&tr);
                    changed = true;
                } else {
                    out.push_str(seg);
                }
            }
            let mut next = i + 2;
            if next < input.len()
                && let Some(ch) = input[next..].chars().next()
            {
                next += ch.len_utf8();
            }
            out.push_str(&input[i..next]);
            i = next;
            seg_start = i;
        } else {
            i += 1;
        }
    }

    if seg_start < input.len() {
        let seg = &input[seg_start..];
        if let Some(tr) = engine.lookup_or_enqueue(seg) {
            out.push_str(&tr);
            changed = true;
        } else {
            out.push_str(seg);
        }
    }

    if changed { Some(out) } else { None }
}

impl Engine {
    fn is_known_player(&self, token: &str) -> bool {
        let clean = token.trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '_');
        if clean.len() < 2 || clean.len() > 24 {
            return false;
        }
        self.known_players
            .read()
            .is_ok_and(|p| p.contains(&clean.to_ascii_lowercase()))
    }

    fn is_google_blocked(&self) -> bool {
        self.google_blocked_until
            .lock()
            .ok()
            .and_then(|g| *g)
            .is_some_and(|until| Instant::now() < until)
    }

    fn mark_google_blocked(&self) {
        if let Ok(mut g) = self.google_blocked_until.lock() {
            *g = Some(Instant::now() + Duration::from_secs(600));
        }
    }

    fn lookup_or_enqueue(&self, raw: &str) -> Option<String> {
        let min_letters = self
            .config
            .read()
            .map(|c| c.min_ascii_letters)
            .unwrap_or(2);
        if !should_translate(raw, min_letters) {
            return None;
        }

        let (lead, core, trail) = split_outer_whitespace(raw);
        if self.is_known_player(core) || is_rank_prefix_only(core) {
            return None;
        }

        let (template, args) = self.normalize_template(core);
        if !should_translate(&template, min_letters) {
            return None;
        }

        if let Ok(known) = self.known_outputs.read()
            && known.contains(&template)
        {
            return None;
        }

        if let Ok(cache) = self.cache.read()
            && let Some(translated_tpl) = cache.get(&template)
        {
            let restored = restore_placeholders(translated_tpl, &args);
            if lead.is_empty() && trail.is_empty() {
                return Some(restored);
            }
            let mut full = String::with_capacity(lead.len() + restored.len() + trail.len());
            full.push_str(lead);
            full.push_str(&restored);
            full.push_str(trail);
            return Some(full);
        }

        if let Ok(mut q) = self.queue.lock() {
            if !q.in_flight.contains(&template) {
                let now = Instant::now();
                let blocked = q
                    .failed_until
                    .get(&template)
                    .is_some_and(|&until| now < until);
                if !blocked && q.pending.len() < 4096 {
                    q.in_flight.insert(template.clone());
                    q.pending.push_back(template);
                    self.queue_cv.notify_one();
                }
            }
        }

        None
    }

    fn normalize_template(&self, input: &str) -> (String, Vec<String>) {
        let mut args: Vec<String> = Vec::new();
        let mut step1 = String::with_capacity(input.len());

        // Pass 1: extract [VIP], [MVP++], [VVIP], [ADMIN] rank tags.
        let bytes = input.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'['
                && let Some(rel_end) = input[i + 1..].find(']')
            {
                let end = i + 1 + rel_end;
                let inner = &input[i + 1..end];
                if is_rank_tag(inner) {
                    let idx = args.len();
                    args.push(input[i..=end].to_owned());
                    step1.push('{');
                    step1.push_str(&idx.to_string());
                    step1.push('}');
                    i = end + 1;
                    continue;
                }
            }
            let ch = input[i..].chars().next().unwrap();
            step1.push(ch);
            i += ch.len_utf8();
        }

        // Pass 2: extract known player names & join/leave actor names.
        let mut step2 = String::with_capacity(step1.len());
        let known_guard = self.known_players.read().ok();
        let mut tokens: Vec<&str> = Vec::new();
        let mut pos = 0;
        while pos < step1.len() {
            let rest = &step1[pos..];
            if let Some(ws_end) = rest.find(|c: char| !c.is_whitespace()) {
                if ws_end > 0 {
                    tokens.push(&rest[..ws_end]);
                    pos += ws_end;
                    continue;
                }
            } else {
                tokens.push(rest);
                break;
            }
            let end = rest
                .find(|c: char| c.is_whitespace())
                .unwrap_or(rest.len());
            tokens.push(&rest[..end]);
            pos += end;
        }

        let low = step1.to_ascii_lowercase();
        let is_notice = low.contains("joined the ")
            || low.contains("left the ")
            || low.contains("slid into the ")
            || low.contains("spooked into the ")
            || low.contains("has joined")
            || low.contains("has left")
            || low.contains("disconnected")
            || low.contains("joined your ")
            || low.contains("left your ");

        let mut extracted_actor = false;
        for tok in tokens {
            if tok.chars().all(char::is_whitespace) || (tok.starts_with('{') && tok.ends_with('}'))
            {
                step2.push_str(tok);
                continue;
            }
            let clean = tok.trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '_');
            let is_known = !clean.is_empty()
                && known_guard
                    .as_ref()
                    .is_some_and(|set| set.contains(&clean.to_ascii_lowercase()));
            let is_actor = is_notice
                && !extracted_actor
                && (3..=16).contains(&clean.len())
                && clean
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_')
                && !matches!(
                    clean.to_ascii_lowercase().as_str(),
                    "you" | "the" | "player" | "someone" | "server" | "lobby" | "guild" | "party"
                );
            if is_known || is_actor {
                extracted_actor = true;
                let idx = args.len();
                args.push(clean.to_owned());
                let placeholder = format!("{{{idx}}}");
                step2.push_str(&tok.replacen(clean, &placeholder, 1));
            } else {
                step2.push_str(tok);
            }
        }
        drop(known_guard);

        let (final_tpl, num_args) = extract_numbers(&step2, args.len());
        args.extend(num_args);
        (final_tpl, args)
    }
}

fn should_translate(s: &str, min_ascii_letters: usize) -> bool {
    let trimmed = s.trim();
    if trimmed.len() < 2 || trimmed.len() > 800 {
        return false;
    }
    if trimmed.starts_with('/')
        || trimmed.starts_with("http://")
        || trimmed.starts_with("https://")
        || trimmed.starts_with("www.")
        || trimmed.contains("://")
    {
        return false;
    }

    let mut ascii_letters = 0usize;
    let mut cjk_chars = 0usize;
    let mut digits = 0usize;
    let mut has_space = false;
    let mut has_underscore = false;
    let mut has_colon = false;
    let mut has_dot = false;

    for ch in trimmed.chars() {
        if ch.is_ascii_alphabetic() {
            ascii_letters += 1;
        } else if ch.is_ascii_digit() {
            digits += 1;
        } else if is_cjk(ch) {
            cjk_chars += 1;
        } else if ch == ' ' {
            has_space = true;
        } else if ch == '_' {
            has_underscore = true;
        } else if ch == ':' {
            has_colon = true;
        } else if ch == '.' {
            has_dot = true;
        }
    }

    if ascii_letters < min_ascii_letters {
        return false;
    }
    if cjk_chars > 0 && ascii_letters < 4 {
        return false;
    }
    if !has_space {
        let has_inner_colon = has_colon && !trimmed.ends_with(':');
        if has_underscore || has_inner_colon {
            return false;
        }
        if has_dot
            && (trimmed.ends_with(".net")
                || trimmed.ends_with(".com")
                || trimmed.ends_with(".org")
                || trimmed.ends_with(".gg"))
        {
            return false;
        }
        if digits > 0 && ascii_letters <= 16 {
            return false;
        }
    }
    true
}

#[inline]
fn is_cjk(ch: char) -> bool {
    matches!(
        ch as u32,
        0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xF900..=0xFAFF | 0x20000..=0x2A6DF
    )
}

fn is_rank_tag(inner: &str) -> bool {
    if inner.is_empty() || inner.len() > 16 || inner.contains(' ') {
        return false;
    }
    let has_upper_or_plus = inner
        .chars()
        .any(|c| c.is_ascii_uppercase() || c == '+' || c == '★' || c == '☆');
    let valid = inner.chars().all(|c| {
        c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '_' | '★' | '☆' | '❤' | '⚔' | '✦')
    });
    has_upper_or_plus && valid
}

fn is_rank_prefix_only(s: &str) -> bool {
    let trimmed = s.trim();
    trimmed.starts_with('[') && trimmed.ends_with(']') && is_rank_tag(&trimmed[1..trimmed.len() - 1])
}

fn split_outer_whitespace(s: &str) -> (&str, &str, &str) {
    let trimmed_start = s.trim_start();
    let lead_len = s.len() - trimmed_start.len();
    let core = trimmed_start.trim_end();
    (&s[..lead_len], core, &s[lead_len + core.len()..])
}

fn extract_numbers(input: &str, start_index: usize) -> (String, Vec<String>) {
    let mut out = String::with_capacity(input.len());
    let mut args = Vec::new();
    let bytes = input.as_bytes();
    let mut i = 0;

    while i < bytes.len() {
        if bytes[i] == b'{'
            && let Some(rel_end) = input[i + 1..].find('}')
            && rel_end > 0
            && input[i + 1..i + 1 + rel_end]
                .bytes()
                .all(|b| b.is_ascii_digit())
        {
            let end = i + 1 + rel_end;
            out.push_str(&input[i..=end]);
            i = end + 1;
            continue;
        }
        let prev_is_alnum = i > 0 && (bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_');
        let starts_num = !prev_is_alnum
            && (bytes[i].is_ascii_digit()
                || ((bytes[i] == b'+' || bytes[i] == b'-' || bytes[i] == b'#')
                    && i + 1 < bytes.len()
                    && bytes[i + 1].is_ascii_digit()));
        if starts_num {
            let start = i;
            if bytes[i] == b'+' || bytes[i] == b'-' || bytes[i] == b'#' {
                i += 1;
            }
            while i < bytes.len()
                && (bytes[i].is_ascii_digit()
                    || matches!(bytes[i], b',' | b'.' | b'/' | b':'))
            {
                i += 1;
            }
            while i > start && matches!(bytes[i - 1], b'.' | b',' | b':' | b'/') {
                i -= 1;
            }
            if i < bytes.len()
                && matches!(bytes[i], b'%' | b'k' | b'K' | b'M' | b'B')
                && (i + 1 == bytes.len() || !bytes[i + 1].is_ascii_alphanumeric())
            {
                i += 1;
            }
            let next_is_alpha = i < bytes.len() && bytes[i].is_ascii_alphabetic();
            if !next_is_alpha && i > start {
                let idx = start_index + args.len();
                args.push(input[start..i].to_owned());
                out.push('{');
                out.push_str(&idx.to_string());
                out.push('}');
                continue;
            } else {
                out.push_str(&input[start..i]);
                continue;
            }
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }

    (out, args)
}

fn restore_placeholders(template: &str, args: &[String]) -> String {
    if args.is_empty() {
        return template.to_owned();
    }
    let mut result = template.to_owned();
    for (idx, val) in args.iter().enumerate() {
        let p1 = format!("{{{idx}}}");
        let p2 = format!("{{ {idx} }}");
        let p3 = format!("｛{idx}｝");
        if result.contains(&p1) {
            result = result.replace(&p1, val);
        } else if result.contains(&p2) {
            result = result.replace(&p2, val);
        } else if result.contains(&p3) {
            result = result.replace(&p3, val);
        }
    }
    result
}

fn worker_loop(engine: Arc<Engine>) {
    loop {
        let item = {
            let mut q = match engine.queue.lock() {
                Ok(g) => g,
                Err(_) => return,
            };
            while q.pending.is_empty() {
                q = match engine.queue_cv.wait(q) {
                    Ok(g) => g,
                    Err(_) => return,
                };
            }
            q.pending.pop_front()
        };

        let Some(item) = item else { continue };
        let cfg = engine.config.read().map(|c| c.clone()).unwrap_or_default();

        match translate_one(&engine, &cfg, &item) {
            Ok(dst) if !dst.trim().is_empty() => {
                let cleaned = postprocess_mc_zh_tw(&item, dst.trim());
                if let (Ok(mut cache), Ok(mut known)) =
                    (engine.cache.write(), engine.known_outputs.write())
                {
                    known.insert(cleaned.clone());
                    cache.insert(item.clone(), cleaned);
                    engine.dirty.store(true, Ordering::Relaxed);
                }
                if let Ok(mut q) = engine.queue.lock() {
                    q.in_flight.remove(&item);
                }
            }
            _ => {
                if let Ok(mut q) = engine.queue.lock() {
                    q.in_flight.remove(&item);
                    q.failed_until
                        .insert(item, Instant::now() + Duration::from_secs(30));
                }
            }
        }
    }
}

fn translate_one(engine: &Engine, cfg: &Config, item: &str) -> Result<String, String> {
    match cfg.provider.as_str() {
        "gemini" if !cfg.api_key.is_empty() => translate_gemini(cfg, item),
        "openai_compatible" if !cfg.api_key.is_empty() => translate_openai(cfg, item),
        "deepl" if !cfg.api_key.is_empty() => translate_deepl(cfg, item),
        "mymemory" => translate_mymemory(&cfg.target_lang, item),
        _ => {
            if engine.is_google_blocked() {
                translate_mymemory(&cfg.target_lang, item)
            } else {
                match translate_google_free(&cfg.target_lang, item) {
                    Ok(res) => Ok(res),
                    Err(_) => {
                        engine.mark_google_blocked();
                        translate_mymemory(&cfg.target_lang, item)
                    }
                }
            }
        }
    }
}

fn curl_request(args: &[&str]) -> Result<String, String> {
    let mut cmd = Command::new("curl");
    cmd.args(["--silent", "--show-error", "--max-time", "8", "-A", "Mozilla/5.0"]);
    cmd.args(args);
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);
    let output = cmd.output().map_err(|e| e.to_string())?;
    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).into_owned());
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn url_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len() * 2);
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            _ => {
                out.push_str(&format!("%{:02X}", b));
            }
        }
    }
    out
}

fn translate_google_free(target_lang: &str, text: &str) -> Result<String, String> {
    let url = format!(
        "https://translate.googleapis.com/translate_a/single?client=gtx&sl=auto&tl={}&dt=t&q={}",
        url_encode(target_lang),
        url_encode(text)
    );
    let body = curl_request(&[&url])?;
    if !body.trim_start().starts_with('[') {
        return Err("google rate limited".to_owned());
    }
    extract_google_first_string(&body).ok_or_else(|| "google parse error".to_owned())
}

fn translate_mymemory(target_lang: &str, text: &str) -> Result<String, String> {
    let url = format!(
        "https://api.mymemory.translated.net/get?q={}&langpair=en|{}",
        url_encode(text),
        url_encode(target_lang)
    );
    let body = curl_request(&[&url])?;
    let val = extract_json_string_field(&body, "translatedText")
        .ok_or_else(|| "mymemory parse error".to_owned())?;
    if val.contains("MYMEMORY WARNING") {
        return Err("mymemory quota".to_owned());
    }
    Ok(val)
}

fn translate_gemini(cfg: &Config, text: &str) -> Result<String, String> {
    let url = format!(
        "https://generativelanguage.googleapis.com/v1beta/models/{}:generateContent?key={}",
        cfg.model.trim(),
        cfg.api_key.trim()
    );
    let prompt = format!(
        "Translate this Minecraft text into natural {} (Traditional Chinese if zh-TW). Preserve {{0}}, {{1}} placeholders exactly. Output ONLY the translated text:\n{}",
        cfg.target_lang, text
    );
    let payload = format!(
        r#"{{"contents":[{{"parts":[{{"text":{}}}]}}],"generationConfig":{{"temperature":0.1}}}}"#,
        json_quote(&prompt)
    );
    let body = curl_request(&[
        "-X",
        "POST",
        "-H",
        "Content-Type: application/json",
        "-d",
        &payload,
        &url,
    ])?;
    extract_json_string_field(&body, "text").ok_or_else(|| "gemini parse error".to_owned())
}

fn translate_openai(cfg: &Config, text: &str) -> Result<String, String> {
    let prompt = format!(
        "Translate this Minecraft text into natural {} (Traditional Chinese if zh-TW). Preserve {{0}}, {{1}} placeholders. Output ONLY the translation:\n{}",
        cfg.target_lang, text
    );
    let payload = format!(
        r#"{{"model":{},"temperature":0.1,"messages":[{{"role":"user","content":{}}}]}}"#,
        json_quote(cfg.model.trim()),
        json_quote(&prompt)
    );
    let auth = format!("Authorization: Bearer {}", cfg.api_key.trim());
    let body = curl_request(&[
        "-X",
        "POST",
        "-H",
        "Content-Type: application/json",
        "-H",
        &auth,
        "-d",
        &payload,
        cfg.base_url.trim(),
    ])?;
    extract_json_string_field(&body, "content").ok_or_else(|| "openai parse error".to_owned())
}

fn translate_deepl(cfg: &Config, text: &str) -> Result<String, String> {
    let target = if cfg.target_lang.eq_ignore_ascii_case("zh-tw") {
        "ZH-HANT"
    } else {
        cfg.target_lang.as_str()
    };
    let payload = format!(
        r#"{{"text":[{}],"target_lang":{}}}"#,
        json_quote(text),
        json_quote(target)
    );
    let auth = format!("Authorization: DeepL-Auth-Key {}", cfg.api_key.trim());
    let body = curl_request(&[
        "-X",
        "POST",
        "-H",
        "Content-Type: application/json",
        "-H",
        &auth,
        "-d",
        &payload,
        cfg.deepl_url.trim(),
    ])?;
    extract_json_string_field(&body, "text").ok_or_else(|| "deepl parse error".to_owned())
}

fn extract_google_first_string(body: &str) -> Option<String> {
    let mut out = String::new();
    let bytes = body.as_bytes();
    let mut i = 0;
    while i + 2 < bytes.len() {
        if bytes[i] == b'[' && bytes[i + 1] == b'"' {
            let (s, next) = parse_json_str(body, i + 1)?;
            out.push_str(&s);
            i = next;
            if let Some(end_seg) = body[i..].find(']') {
                i += end_seg + 1;
                if body.as_bytes().get(i) == Some(&b']') {
                    break;
                }
                continue;
            }
        }
        i += 1;
    }
    if out.is_empty() { None } else { Some(out) }
}

fn extract_json_string_field(body: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\"");
    let mut search_from = 0;
    while let Some(pos) = body[search_from..].find(&needle) {
        let mut i = search_from + pos + needle.len();
        let rest = &body[i..];
        let trimmed = rest.trim_start();
        i += rest.len() - trimmed.len();
        if body.as_bytes().get(i) == Some(&b':') {
            i += 1;
            let rest2 = &body[i..];
            let trimmed2 = rest2.trim_start();
            i += rest2.len() - trimmed2.len();
            if body.as_bytes().get(i) == Some(&b'"') {
                return parse_json_str(body, i).map(|(s, _)| s);
            }
        }
        search_from = i.max(search_from + 1);
    }
    None
}

fn parse_json_str(s: &str, start_quote: usize) -> Option<(String, usize)> {
    let bytes = s.as_bytes();
    if bytes.get(start_quote) != Some(&b'"') {
        return None;
    }
    let mut out = String::new();
    let mut i = start_quote + 1;
    while i < bytes.len() {
        match bytes[i] {
            b'"' => return Some((out, i + 1)),
            b'\\' => {
                i += 1;
                match *bytes.get(i)? {
                    b'"' => out.push('"'),
                    b'\\' => out.push('\\'),
                    b'/' => out.push('/'),
                    b'n' => out.push('\n'),
                    b'r' => out.push('\r'),
                    b't' => out.push('\t'),
                    b'u' => {
                        let hex = s.get(i + 1..i + 5)?;
                        if let Ok(code) = u32::from_str_radix(hex, 16)
                            && let Some(ch) = char::from_u32(code)
                        {
                            out.push(ch);
                        }
                        i += 4;
                    }
                    other => out.push(other as char),
                }
                i += 1;
            }
            _ => {
                let ch = s[i..].chars().next()?;
                out.push(ch);
                i += ch.len_utf8();
            }
        }
    }
    None
}

fn json_quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn cache_saver_loop(engine: Arc<Engine>) {
    loop {
        thread::sleep(Duration::from_secs(5));
        if !engine.dirty.swap(false, Ordering::Relaxed) {
            continue;
        }
        let snapshot = match engine.cache.read() {
            Ok(c) => c.clone(),
            Err(_) => continue,
        };
        let mut json = String::from("{\n");
        let len = snapshot.len();
        for (idx, (k, v)) in snapshot.iter().enumerate() {
            json.push_str("  ");
            json.push_str(&json_quote(k));
            json.push_str(": ");
            json.push_str(&json_quote(v));
            if idx + 1 < len {
                json.push(',');
            }
            json.push('\n');
        }
        json.push_str("}\n");
        let tmp = engine.cache_path.with_extension("json.tmp");
        if fs::write(&tmp, json).is_ok() {
            let _ = fs::rename(&tmp, &engine.cache_path);
        }
    }
}

fn load_or_create_config(path: &Path) -> Config {
    if let Ok(raw) = fs::read_to_string(path) {
        parse_simple_toml(&raw)
    } else {
        let _ = fs::write(path, DEFAULT_CONFIG_TOML);
        Config::default()
    }
}

fn parse_simple_toml(raw: &str) -> Config {
    let mut cfg = Config::default();
    for line in raw.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with('[') {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let key = k.trim();
        let val = v.trim().trim_matches('"');
        match key {
            "enabled" => cfg.enabled = val == "true",
            "target_lang" => cfg.target_lang = val.to_owned(),
            "provider" => cfg.provider = val.to_owned(),
            "api_key" => cfg.api_key = val.to_owned(),
            "base_url" => cfg.base_url = val.to_owned(),
            "model" => cfg.model = val.to_owned(),
            "deepl_url" => cfg.deepl_url = val.to_owned(),
            "worker_threads" => {
                if let Ok(n) = val.parse() {
                    cfg.worker_threads = n;
                }
            }
            "min_ascii_letters" => {
                if let Ok(n) = val.parse() {
                    cfg.min_ascii_letters = n;
                }
            }
            _ => {}
        }
    }
    cfg
}

fn load_cache(path: &Path) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let Ok(raw) = fs::read_to_string(path) else {
        return map;
    };
    let bytes = raw.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'"' {
            if let Some((key, after_k)) = parse_json_str(&raw, i) {
                i = after_k;
                while i < bytes.len() && (bytes[i].is_ascii_whitespace() || bytes[i] == b':') {
                    i += 1;
                }
                if bytes.get(i) == Some(&b'"')
                    && let Some((val, after_v)) = parse_json_str(&raw, i)
                {
                    map.insert(key, val);
                    i = after_v;
                    continue;
                }
            }
        }
        i += 1;
    }
    map
}

fn resolve_game_dir() -> PathBuf {
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        if (arg == "--gameDir" || arg == "--game-dir")
            && let Some(val) = args.next()
        {
            return PathBuf::from(val);
        }
        if let Some(val) = arg
            .strip_prefix("--gameDir=")
            .or_else(|| arg.strip_prefix("--game-dir="))
        {
            return PathBuf::from(val);
        }
    }
    #[cfg(windows)]
    if let Ok(appdata) = std::env::var("APPDATA") {
        return PathBuf::from(appdata).join("horizon");
    }
    PathBuf::from(".")
}

fn postprocess_mc_zh_tw(src: &str, dst: &str) -> String {
    let mut out = dst.to_owned();
    let src_low = src.to_ascii_lowercase();
    if src_low.contains("bow") {
        out = out.replace("船首", "弓箭").replace("鞠躬", "弓箭");
    }
    if src_low.contains("damage") {
        out = out
            .replace("損壞", "傷害")
            .replace("損害", "傷害")
            .replace("破壞", "傷害");
    }
    if src_low.contains("deal") && (src_low.contains("damage") || src_low.contains("dmg")) {
        out = out.replace("交易", "造成").replace("處理", "造成");
    }
    if src_low.contains("crit") {
        out = out.replace("關鍵", "暴擊");
    }
    if src_low.contains("mob") {
        out = out.replace("暴徒", "怪物").replace("黑手黨", "怪物");
    }
    const TERMS: &[(&str, &str)] = &[
        ("末影", "終界"),
        ("末地", "終界"),
        ("下界", "地獄"),
        ("天空方塊", "空島生存"),
        ("红石", "紅石"),
        ("钻石", "鑽石"),
        ("绿宝石", "綠寶石"),
        ("金币", "金幣"),
        ("经验", "經驗"),
        ("等级", "等級"),
        ("伤害", "傷害"),
        ("防御", "防禦"),
        ("冷却", "冷卻"),
    ];
    for &(from, to) in TERMS {
        if out.contains(from) {
            out = out.replace(from, to);
        }
    }
    out
}

fn seed_common_entries(cache: &mut HashMap<String, String>) {
    const SEEDS: &[(&str, &str)] = &[
        ("SkyBlock Menu", "空島選單"),
        ("Click to view!", "點擊查看！"),
        ("Click to open!", "點擊開啟！"),
        ("Right-click to view recipes!", "右鍵點擊查看配方！"),
        ("Right-click to open!", "右鍵點擊開啟！"),
        ("Auction House", "拍賣場"),
        ("Auction Master", "拍賣大師"),
        ("Bazaar", "市集"),
        ("Banker", "銀行員"),
        ("Skills", "技能"),
        ("Collections", "收藏"),
        ("Recipe Book", "配方書"),
        ("Storage", "倉庫"),
        ("Ender Chest", "終界箱"),
        ("Wardrobe", "衣櫃"),
        ("Pets", "寵物"),
        ("Fast Travel", "快速傳送"),
        ("Go Back", "返回"),
        ("Close", "關閉"),
        ("Current:", "目前："),
        ("Tier:", "階級："),
        ("Prestige:", "聲望："),
        ("Level:", "等級："),
        ("Gold:", "金幣："),
        ("Status:", "狀態："),
        ("Damage:", "傷害："),
        ("Strength:", "力量："),
        ("Crit Chance:", "暴擊機率："),
        ("Crit Damage:", "暴擊傷害："),
        ("Health:", "生命值："),
        ("Defense:", "防禦力："),
        ("Speed:", "速度："),
        ("Intelligence:", "魔力："),
        ("Mana:", "魔力："),
        ("Purse:", "錢包："),
        ("Bits:", "點數："),
        ("Each tier:", "每個階級："),
        ("Max tier unlocked!", "已解鎖最高階級！"),
        ("Deal {0} bow damage.", "造成 {0} 弓箭傷害。"),
        ("Deal {0} melee damage.", "造成 {0} 近戰傷害。"),
        ("Deal {0} damage.", "造成 {0} 傷害。"),
        ("{0} joined the lobby!", "{0} 加入了大廳！"),
        ("{0} {1} joined the lobby!", "{0} {1} 加入了大廳！"),
        ("{0} slid into the lobby!", "{0} 滑進了大廳！"),
        ("{0} {1} slid into the lobby!", "{0} {1} 滑進了大廳！"),
        ("{0} joined the game", "{0} 加入了遊戲"),
        ("{0} {1} joined the game", "{0} {1} 加入了遊戲"),
        ("{0} left the game", "{0} 離開了遊戲"),
        ("{0} {1} left the game", "{0} {1} 離開了遊戲"),
    ];
    for &(k, v) in SEEDS {
        cache.entry(k.to_owned()).or_insert_with(|| v.to_owned());
    }
}
