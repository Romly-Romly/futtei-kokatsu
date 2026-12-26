// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Romly

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use regex::Regex;
use serde::{Deserialize, Serialize};
use tauri::menu::{CheckMenuItem, Menu, MenuItem};
use tauri::tray::TrayIconBuilder;
// クリック種別の判定は Windows 側のトレイイベント処理でしか使わない。macOS はメニュー表示をビルダー設定に委ねるためこれらの型を参照しない。
#[cfg(not(target_os = "macos"))]
use tauri::tray::{MouseButton, MouseButtonState, TrayIconEvent};
use tauri::image::Image;
use tauri::{Emitter, Manager, Theme};

// 利用枠を取得する間隔。窓の開閉と無関係に常駐スレッドがこの周期で測り続ける。
const POLL_INTERVAL: Duration = Duration::from_secs(600);

// フォーカスを失ってから自動でトレイへ畳むまでの猶予。枠なしウィンドウの縁を掴んでリサイズを始めると、窓は前面のままなのに一過性のフォーカス喪失イベントが飛ぶ。これを真に受けて即座に畳むとリサイズできないため、この間だけ待って本当に前面を失ったままかを確かめてから畳む。
const BLUR_HIDE_GRACE: Duration = Duration::from_millis(150);

// エラーログ(error.log)の上限サイズ。追記でこれを超えたら古い行から捨て、失敗が続いても際限なく育たないようにする。
const ERROR_LOG_MAX_BYTES: usize = 64 * 1024;

// トレイアイコンを生成後に取り出して操作するための固定 id。ツールチップ更新コマンドが tray_by_id で参照する。
const TRAY_ID: &str = "main-tray";

// トレイアイコン・ウィンドウアイコンの描画対象にする利用枠のキー。meter_key がラベルから導出するキーと同じ表記で持つ。
const METER_SESSION: &str = "session";
const METER_WEEK_ALL: &str = "week_all";
const METER_WEEK_FABLE: &str = "week_fable";

// /usage のメーター行を照合する正規表現。
// 行頭が "Current" の行だけを対象に、ラベル・消費%・任意のリセット時刻文字列を取り出す。
// "% used" の後には中点(U+00B7)で区切られた項目が並ぶ。"resets" で始まる項目だけを取り出し、それより前の項目("56m of 5h"・"day 5 of 7" 等)は種類を問わず読み飛ばす。
// 末尾の分析ブロックにも%を含む行はあるが、"Current ...:" の形を取らないためここには掛からない。
static RE_METER_LINE: LazyLock<Regex> = LazyLock::new(|| {
	Regex::new(r"^Current\s+([^:]+):\s*(\d+)% used(?:\s*·[^·]*)*?(?:\s*·\s*resets\s*(.+))?$").unwrap()
});

// メーター行の書き出し。この書き出しを持つのに RE_METER_LINE で読み取れない行は、/usage の書式が変わった兆候として扱う。
const METER_LINE_PREFIX: &str = "Current ";

// 1つの利用枠メーター。resets は省略される場合があるため Option とする。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Meter {
	pub used_pct: u8,
	pub resets: Option<String>,
}

// /usage が返すメーター一式をまとめた結果。meters はラベル由来のキー(session・week_all・week_fable 等)で引く。labels はキーごとの応答上のラベル文字列で、フロントが辞書に無い枠を表示するときの名前に使う。raw は表示・診断のため整形前テキストを保持する。
#[derive(Debug, Clone, Serialize)]
pub struct Usage {
	pub meters: BTreeMap<String, Meter>,
	pub labels: BTreeMap<String, String>,
	pub raw: String,
}

// 1時点の測定結果。時系列として履歴ファイルへ1行ずつ蓄積する。嵩む raw は保存しない。メーターは serde(flatten) で ts と同じ階層へ並べ、各行を {"ts":…,"session":{…},"week_all":{…},…} の平坦な JSON にする。枠の増減があってもこの形のまま蓄積でき、値が null の枠を含む行も読める。
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Sample {
	ts: u64,
	#[serde(flatten)]
	meters: BTreeMap<String, Option<Meter>>,
}


// 設定ウィンドウで操作する永続設定。theme と language は将来の全面ローカライズも見据えて文字列で持つ。show_trend は消費傾向ヒートマップの表示有無、date_format は日付の表示形式、heat_palette は消費傾向ヒートマップの配色(standard/parula/turbo/gray)。tray_style はトレイ(メニューバー)アイコンの図柄で "burndown-session"(セッション枠の簡易バーンダウン)・"burndown-week"(週次全モデル枠の簡易バーンダウン)・"burndown-week-fable"(週次 Fable 枠の簡易バーンダウン)・"gauge"(リング＋扇形のゲージ)のいずれか。hide_on_blur はウィンドウがフォーカスを失った時に自動でトレイへ隠すか。misskey_host は、グラフの画像を Misskey へ投稿する時に投稿画面を開くサーバーで、利用者の入力をそのまま持つ(空なら未設定)。serde(default) を付け、項目が増えても古い設定ファイルが読めるようにする。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
struct Settings {
	theme: String,
	language: String,
	show_trend: bool,
	date_format: String,
	heat_palette: String,
	tray_style: String,
	hide_on_blur: bool,
	misskey_host: String,
}

impl Default for Settings {
	fn default() -> Self {
		Settings {
			theme: "system".to_string(),
			language: "system".to_string(),
			show_trend: true,
			date_format: "intl".to_string(),
			heat_palette: "standard".to_string(),
			tray_style: "burndown-session".to_string(),
			hide_on_blur: false,
			misskey_host: String::new(),
		}
	}
}










// 起動する claude 実行ファイルのパスを決める。シェルを介さず直接起動して引数化けを避けるため、Windows では npm グローバル配下の claude.exe を優先する。macOS では Finder から起動した GUI アプリにシェルの PATH が渡らないため、既知の設置場所を順に探す。
fn resolve_claude_bin() -> PathBuf {
	// 環境変数による明示指定があれば最優先で使う。
	if let Ok(p) = std::env::var("CLAUDE_BIN") {
		return PathBuf::from(p);
	}

	#[cfg(windows)]
	{
		if let Ok(appdata) = std::env::var("APPDATA") {
			let exe = PathBuf::from(appdata)
				.join("npm/node_modules/@anthropic-ai/claude-code/bin/claude.exe");
			if exe.exists() {
				return exe;
			}
		}
		PathBuf::from("claude.exe")
	}

	#[cfg(not(windows))]
	{
		// GUI アプリとして起動されると launchd 由来の最小限の PATH しか受け取らず、PATH 探索では claude を見つけられないことがある。ネイティブインストーラ・Homebrew (Apple Silicon)・/usr/local (Intel Homebrew や npm グローバル) の順に既知の設置場所を確かめる。
		let mut candidates: Vec<PathBuf> = Vec::new();
		if let Ok(home) = std::env::var("HOME") {
			candidates.push(PathBuf::from(home).join(".local/bin/claude"));
		}
		candidates.push(PathBuf::from("/opt/homebrew/bin/claude"));
		candidates.push(PathBuf::from("/usr/local/bin/claude"));
		for exe in candidates {
			if exe.exists() {
				return exe;
			}
		}
		PathBuf::from("claude")
	}
}










// claude を直接起動して /usage の JSON を取得し、結果テキストを返す。標準入力は空のまま閉じることで非対話起動時の待ち時間を避ける。
fn fetch_usage_text() -> Result<String, String> {
	let bin = resolve_claude_bin();
	let mut cmd = Command::new(&bin);
	cmd.args(["-p", "/usage", "--output-format", "json"])
		.stdin(Stdio::null())
		.stdout(Stdio::piped())
		.stderr(Stdio::piped());

	// 起動する claude はコンソールアプリのため、GUI プロセスから直接起動すると既定では起動のたびにコンソール窓が開く。Windows では CREATE_NO_WINDOW を付けてこれを抑止する。
	#[cfg(windows)]
	{
		use std::os::windows::process::CommandExt;
		const CREATE_NO_WINDOW: u32 = 0x0800_0000;
		cmd.creation_flags(CREATE_NO_WINDOW);
	}

	let output = cmd
		.output()
		.map_err(|e| format!("claude の起動に失敗しました ({}): {}", bin.display(), e))?;

	if !output.status.success() {
		return Err(format!(
			"claude が異常終了しました (code {:?}): {}",
			output.status.code(),
			String::from_utf8_lossy(&output.stderr).trim()
		));
	}

	let stdout = String::from_utf8_lossy(&output.stdout);
	let envelope: serde_json::Value = serde_json::from_str(&stdout)
		.map_err(|e| format!("JSON エンベロープの解析に失敗しました: {}", e))?;

	// 取得が正常に完了したことを is_error と subtype の双方で確認する。
	let ok = envelope.get("is_error").and_then(|v| v.as_bool()) == Some(false)
		&& envelope.get("subtype").and_then(|v| v.as_str()) == Some("success");
	if !ok {
		return Err("claude が success 以外の結果を返しました".to_string());
	}

	let result = envelope
		.get("result")
		.and_then(|v| v.as_str())
		.ok_or("エンベロープに result テキストがありません")?;
	Ok(result.to_string())
}










// メーター行のラベルから履歴・表示のキーを導出する。括弧の前の最初の語を主部、括弧内の最初の語を修飾部とし、それぞれ小文字の英数字へ正規化して "主部_修飾部" と繋ぐ。"session" → "session"、"week (all models)" → "week_all"、"week (Sonnet only)" → "week_sonnet"、"week (Fable)" → "week_fable" となり、未知のラベルも同じ規則で機械的にキー化される。正規化で主部が空になるラベルは空文字列を返し、呼び出し側で読み飛ばす。
fn meter_key(label: &str) -> String {
	let (base, qual) = match label.split_once('(') {
		Some((b, q)) => (b, q.split(')').next().unwrap_or("")),
		None => (label, ""),
	};
	let norm = |s: &str| -> String {
		s.split_whitespace()
			.next()
			.unwrap_or("")
			.chars()
			.filter(|c| c.is_ascii_alphanumeric())
			.map(|c| c.to_ascii_lowercase())
			.collect()
	};
	let base = norm(base);
	let qual = norm(qual);
	if base.is_empty() || qual.is_empty() {
		base
	} else {
		format!("{}_{}", base, qual)
	}
}










// /usage の1行をメーターとして読み取り、キー・応答上のラベル・メーターの組を返す。メーター行でない行と、キーや消費%を取り出せない行では None を返す。
fn parse_meter_line(line: &str) -> Option<(String, String, Meter)> {
	let caps = RE_METER_LINE.captures(line.trim())?;
	let label = caps.get(1).map(|m| m.as_str().trim()).unwrap_or("");
	let key = meter_key(label);
	if key.is_empty() {
		return None;
	}
	let used_pct = caps.get(2)?.as_str().parse().ok()?;
	let resets = caps.get(3).map(|m| m.as_str().trim().to_string());
	Some((key, label.to_string(), Meter { used_pct, resets }))
}










// /usage の整形テキストから利用枠メーターを抽出する。各行を parse_meter_line で読み取り、ラベル由来のキーで meters と labels へ集める。応答に無い枠は単に現れないだけなので、枠が増減してもここは変わらない。
fn parse_usage(text: &str) -> Usage {
	let mut meters = BTreeMap::new();
	let mut labels = BTreeMap::new();
	for line in text.lines() {
		if let Some((key, label, meter)) = parse_meter_line(line) {
			labels.insert(key.clone(), label);
			meters.insert(key, meter);
		}
	}
	Usage { meters, labels, raw: text.to_string() }
}










// /usage の整形テキストから、メーター行の書き出しを持つのにメーターとして読み取れなかった行を返す。
fn unparsed_meter_lines(text: &str) -> Vec<String> {
	text.lines()
		.map(str::trim)
		.filter(|line| line.starts_with(METER_LINE_PREFIX) && parse_meter_line(line).is_none())
		.map(str::to_string)
		.collect()
}










// 診断メッセージへ載せるため、応答テキストを空白を畳んだ1行にして先頭だけ切り出す。多バイト文字を割らないよう文字単位で数える。
fn excerpt(text: &str) -> String {
	let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
	const LIMIT: usize = 200;
	let chars: Vec<char> = collapsed.chars().collect();
	if chars.len() > LIMIT {
		format!("{}…", chars[..LIMIT].iter().collect::<String>())
	} else {
		collapsed
	}
}










// claude から利用枠を取得しメーター一式へ分解する。表示と履歴蓄積の双方がこの経路を通る。1枠も読み取れなかったときは応答の冒頭を添えてエラーとし、原因を追える形にするとともに空サンプルの蓄積を防ぐ。
fn fetch_usage() -> Result<Usage, String> {
	let text = fetch_usage_text()?;
	let usage = parse_usage(&text);
	if usage.meters.is_empty() {
		return Err(format!(
			"claude の応答から利用枠を読み取れませんでした。応答冒頭: {}",
			excerpt(&usage.raw)
		));
	}
	Ok(usage)
}










// 現在時刻を Unix エポックからのミリ秒で返す。
fn now_ms() -> u64 {
	SystemTime::now()
		.duration_since(UNIX_EPOCH)
		.map(|d| d.as_millis() as u64)
		.unwrap_or(0)
}










// 履歴ファイル(JSON Lines)のパス。アプリのデータディレクトリ直下に置く。
fn history_path(app: &tauri::AppHandle) -> Result<PathBuf, String> {
	let dir = app
		.path()
		.app_data_dir()
		.map_err(|e| format!("データディレクトリの取得に失敗しました: {}", e))?;
	Ok(dir.join("history.jsonl"))
}










// 1サンプルを履歴ファイルへ追記する。親ディレクトリが無ければ作る。
fn append_sample_to(path: &Path, sample: &Sample) -> Result<(), String> {
	if let Some(parent) = path.parent() {
		fs::create_dir_all(parent).map_err(|e| format!("ディレクトリの作成に失敗しました: {}", e))?;
	}
	let line = serde_json::to_string(sample).map_err(|e| format!("サンプルの直列化に失敗しました: {}", e))?;
	let mut file = OpenOptions::new()
		.create(true)
		.append(true)
		.open(path)
		.map_err(|e| format!("履歴ファイルを開けませんでした: {}", e))?;
	writeln!(file, "{}", line).map_err(|e| format!("履歴への書き込みに失敗しました: {}", e))?;
	Ok(())
}










// 取得した利用枠を現在時刻付きのサンプルにして履歴へ追記する。応答に現れた枠だけを書き、無い枠のキーは行へ含めない。
fn append_sample(app: &tauri::AppHandle, usage: &Usage) -> Result<(), String> {
	let sample = Sample {
		ts: now_ms(),
		meters: usage.meters.iter().map(|(k, m)| (k.clone(), Some(m.clone()))).collect(),
	};
	append_sample_to(&history_path(app)?, &sample)
}










// 履歴ファイルを読み、各行をサンプルへ復元する。ファイルが無ければ空とし、壊れた行は飛ばす。
fn read_history_from(path: &Path) -> Result<Vec<Sample>, String> {
	let text = match fs::read_to_string(path) {
		Ok(t) => t,
		Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
		Err(e) => return Err(format!("履歴ファイルの読み込みに失敗しました: {}", e)),
	};
	let samples = text
		.lines()
		.filter(|line| !line.trim().is_empty())
		.filter_map(|line| serde_json::from_str::<Sample>(line).ok())
		.collect();
	Ok(samples)
}










// 蓄積済みの時系列サンプルを古い順に返す。
fn read_history(app: &tauri::AppHandle) -> Result<Vec<Sample>, String> {
	read_history_from(&history_path(app)?)
}










// 設定ファイル(JSON)のパス。履歴と同じくアプリのデータディレクトリ直下に置く。
fn settings_path(app: &tauri::AppHandle) -> Result<PathBuf, String> {
	let dir = app
		.path()
		.app_data_dir()
		.map_err(|e| format!("データディレクトリの取得に失敗しました: {}", e))?;
	Ok(dir.join("settings.json"))
}










// エラーログ(error.log)のパス。履歴や設定と同じくアプリのデータディレクトリ直下に置く。
fn error_log_path(app: &tauri::AppHandle) -> Result<PathBuf, String> {
	let dir = app
		.path()
		.app_data_dir()
		.map_err(|e| format!("データディレクトリの取得に失敗しました: {}", e))?;
	Ok(dir.join("error.log"))
}










// 失敗内容を現地日時付きで error.log へ1行追記する。配布版はコンソールを持たず標準エラーは捨てられるため、後から失敗を追えるようファイルへ残す。開発時に見えるよう標準エラーへも同じ内容を流す。ファイルが上限を超えたら古い行から捨てて肥大化を防ぐ。ログ書き込み自体の失敗は計測を妨げないよう握り潰す。
fn log_error(app: &tauri::AppHandle, message: &str) {
	eprintln!("{}", message);
	let path = match error_log_path(app) {
		Ok(p) => p,
		Err(_) => return,
	};
	if let Some(parent) = path.parent() {
		let _ = fs::create_dir_all(parent);
	}
	let stamp = chrono::Local::now().format("%Y-%m-%d %H:%M:%S");
	let mut content = fs::read_to_string(&path).unwrap_or_default();
	content.push_str(&format!("{} {}\n", stamp, message));
	// 上限を超えたら、末尾から数えて上限内に収まる最初の行頭まで先頭を切り落とす。改行(ASCII)の直後で切るため文字境界を跨がない。
	if content.len() > ERROR_LOG_MAX_BYTES {
		let target = content.len() - ERROR_LOG_MAX_BYTES;
		if let Some(cut) = content.match_indices('\n').map(|(i, _)| i + 1).find(|&i| i >= target) {
			content = content[cut..].to_string();
		}
	}
	let _ = fs::write(&path, content);
}










// 読み取れなかったメーター行のうち、エラーログへ記録済みのもの。行の ':' より前の部分を控える。
// 消費%が変わるたびに同じ枠の行を記録し直さないよう、枠ごとに起動中1度だけ記録するために使う。
static LOGGED_UNPARSED_LINES: LazyLock<Mutex<BTreeSet<String>>> = LazyLock::new(|| Mutex::new(BTreeSet::new()));



// 取得した応答の中に、メーター行の書き出しを持つのに読み取れなかった行があればエラーログへ記録する。
// 読み取れた枠が1つでもあると取得は成功として扱われるため、/usage の書式が変わって一部の枠だけが欠けた場合はここでしか気付けない。
fn log_unparsed_meter_lines(app: &tauri::AppHandle, usage: &Usage) {
	for line in unparsed_meter_lines(&usage.raw) {
		let head = line.split(':').next().unwrap_or("").to_string();
		if LOGGED_UNPARSED_LINES.lock().unwrap().insert(head) {
			log_error(app, &format!("利用枠の行を読み取れませんでした: {}", excerpt(&line)));
		}
	}
}










// 設定ファイルを読む。ファイルが無い・壊れている場合は既定値を返し、初回起動でも破綻しないようにする。
fn read_settings(app: &tauri::AppHandle) -> Settings {
	let path = match settings_path(app) {
		Ok(p) => p,
		Err(_) => return Settings::default(),
	};
	match fs::read_to_string(&path) {
		Ok(text) => serde_json::from_str(&text).unwrap_or_default(),
		Err(_) => Settings::default(),
	}
}










// 設定ファイルへ書き出す。親ディレクトリが無ければ作る。後から見て分かるよう整形して保存する。
fn write_settings(app: &tauri::AppHandle, settings: &Settings) -> Result<(), String> {
	let path = settings_path(app)?;
	if let Some(parent) = path.parent() {
		fs::create_dir_all(parent).map_err(|e| format!("ディレクトリの作成に失敗しました: {}", e))?;
	}
	let text = serde_json::to_string_pretty(settings).map_err(|e| format!("設定の直列化に失敗しました: {}", e))?;
	fs::write(&path, text).map_err(|e| format!("設定ファイルの書き込みに失敗しました: {}", e))?;
	Ok(())
}










// 設定の theme 文字列を Tauri のテーマ指定へ移す。light/dark 以外(system など)は None とし、OS のテーマに従わせる。
fn theme_from_setting(theme: &str) -> Option<Theme> {
	match theme {
		"light" => Some(Theme::Light),
		"dark" => Some(Theme::Dark),
		_ => None,
	}
}










// 設定のテーマをメインウィンドウへ適用する。set_theme は webview の prefers-color-scheme を切り替えるため、これだけで CSS のダーク配色が追従する。Windows ではネイティブのタイトルバーの明暗もこの呼び出しに追従する。
fn apply_theme(app: &tauri::AppHandle, settings: &Settings) {
	if let Some(window) = app.get_webview_window("main") {
		let _ = window.set_theme(theme_from_setting(&settings.theme));
	}
}










// フォーカスを失った時に自動でトレイへ隠す設定の現在値。フォーカス変化イベントのたびに設定ファイルを読み直さずに済むよう、起動時と設定保存時にここへ写し取り、ウィンドウイベントハンドラからはこの値を見る。
static HIDE_ON_BLUR: AtomicBool = AtomicBool::new(false);

// Windows の共有 UI を開いている間は真。共有 UI が前面に出るとウィンドウはフォーカスを失い、フォーカスを失った時に隠す設定ではウィンドウと一緒に共有 UI まで閉じてしまうため、この間はウィンドウを隠さない。
// 共有 UI を開く時に立て、共有が終わった時・取り消された時と、ウィンドウがフォーカスを取り戻した時に落とす。
static SHARE_UI_OPEN: AtomicBool = AtomicBool::new(false);










// 利用枠を周期取得して履歴へ蓄積する常駐スレッドを起こす。起動直後に1度測り、以後 POLL_INTERVAL ごとに測る。取得や追記の失敗はエラーログへ記録し、計測自体は止めない。
fn start_poller(app: tauri::AppHandle) {
	std::thread::spawn(move || loop {
		match fetch_usage() {
			Ok(usage) => {
				log_unparsed_meter_lines(&app, &usage);
				if let Err(e) = append_sample(&app, &usage) {
					log_error(&app, &format!("履歴の追記に失敗しました: {}", e));
				}
				// 新しいサンプルが採れたことをフロントエンドへ通知し、画面を自動で追従させる。
				let _ = app.emit("usage-updated", &usage);
				// 取得したばかりの消費率をトレイアイコンとウィンドウアイコンへ反映する。
				update_tray_icon(&app, &usage);
				update_window_icon(&app, &usage);
			}
			Err(e) => log_error(&app, &format!("利用枠の取得に失敗しました: {}", e)),
		}
		std::thread::sleep(POLL_INTERVAL);
	});
}










// フロントエンドから呼ばれる残量取得コマンド。現在の利用枠を取得して返す。履歴の蓄積は常駐スレッドが担う。取得した値はトレイアイコンとウィンドウアイコンへも反映し、手動更新でもアイコンが追従するようにする。取得に失敗したら常駐スレッドと同じくエラーログへ記録する。
#[tauri::command]
fn get_usage(app: tauri::AppHandle) -> Result<Usage, String> {
	let usage = match fetch_usage() {
		Ok(usage) => usage,
		Err(e) => {
			log_error(&app, &format!("利用枠の取得に失敗しました: {}", e));
			return Err(e);
		}
	};
	log_unparsed_meter_lines(&app, &usage);
	update_tray_icon(&app, &usage);
	update_window_icon(&app, &usage);
	Ok(usage)
}










// 蓄積済みの時系列サンプルをフロントエンドへ返すコマンド。
#[tauri::command]
fn get_history(app: tauri::AppHandle) -> Result<Vec<Sample>, String> {
	read_history(&app)
}










// エラーログをファイラーで選択表示するコマンド。ファイルがまだ無いときは空で作ってから開き、押しても何も起きない状態を避ける。
#[tauri::command]
fn open_error_log(app: tauri::AppHandle) -> Result<(), String> {
	let path = error_log_path(&app)?;
	if let Some(parent) = path.parent() {
		fs::create_dir_all(parent).map_err(|e| format!("ディレクトリの作成に失敗しました: {}", e))?;
	}
	if !path.exists() {
		fs::write(&path, "").map_err(|e| format!("エラーログの作成に失敗しました: {}", e))?;
	}
	reveal_in_file_manager(&path)
}










// 指定したファイルをファイラーで選択状態にして表示する。Windows は explorer の /select、macOS は open -R を使う。
#[cfg(windows)]
fn reveal_in_file_manager(path: &Path) -> Result<(), String> {
	// explorer は /select とパスをカンマ区切りの1引数として解釈する。分けて渡すと選択が効かないため、OsString に連結してから渡す。
	let mut arg = std::ffi::OsString::from("/select,");
	arg.push(path);
	// explorer は選択表示に成功しても終了コード 1 を返すため、終了コードは検査せず起動できたかどうかだけを見る。
	Command::new("explorer.exe")
		.arg(arg)
		.spawn()
		.map_err(|e| format!("エクスプローラーの起動に失敗しました: {}", e))?;
	Ok(())
}




#[cfg(not(windows))]
fn reveal_in_file_manager(path: &Path) -> Result<(), String> {
	Command::new("open")
		.arg("-R")
		.arg(path)
		.spawn()
		.map_err(|e| format!("Finder の起動に失敗しました: {}", e))?;
	Ok(())
}










// 永続設定をフロントエンドへ返すコマンド。初回はファイルが無いため既定値が返る。
#[tauri::command]
fn get_settings(app: tauri::AppHandle) -> Settings {
	read_settings(&app)
}










// フロントエンドから受け取った設定を保存し、テーマとトレイアイコンを即座に反映するコマンド。トレイの図柄(バーンダウン/ゲージ)や対象枠の切替を、新たな取得を待たずに直近の値で描き直す。
#[tauri::command]
fn set_settings(app: tauri::AppHandle, settings: Settings) -> Result<(), String> {
	write_settings(&app, &settings)?;
	apply_theme(&app, &settings);
	// フォーカス喪失時に隠す設定はウィンドウイベントハンドラが参照するため、保存のたびにランタイムのフラグへ写す。
	HIDE_ON_BLUR.store(settings.hide_on_blur, Ordering::Relaxed);
	// 設定画面の図柄ピッカーから変えたときも、トレイメニューの図柄選択のチェックを現在値へ合わせる。
	sync_tray_style_checks(&app, &settings.tray_style);
	if let Some(usage) = latest_usage(&app) {
		update_tray_icon(&app, &usage);
	}
	Ok(())
}










// ログイン時の自動起動が現在有効かを返すコマンド。登録状態は settings.json ではなくレジストリの Run キーが持つため、プラグイン経由で実際の登録有無を読む。利用者がタスクマネージャー等から外部で変えていても実状態を映せる。読み取りに失敗したときは未登録として false を返す。
#[tauri::command]
fn get_autostart(app: tauri::AppHandle) -> bool {
	use tauri_plugin_autostart::ManagerExt;
	app.autolaunch().is_enabled().unwrap_or(false)
}










// ログイン時の自動起動を登録・解除するコマンド。enable でレジストリの Run キーへ起動コマンドを書き、disable でその値を消す。
#[tauri::command]
fn set_autostart(app: tauri::AppHandle, enabled: bool) -> Result<(), String> {
	use tauri_plugin_autostart::ManagerExt;
	let manager = app.autolaunch();
	let outcome = if enabled { manager.enable() } else { manager.disable() };
	outcome.map_err(|e| format!("自動起動の設定変更に失敗しました: {}", e))
}










// フロントが組み立てた要約一行をトレイのツールチップへ反映する。窓を隠していても webview は生きているため、隠したままでも最新の判定をトレイへ降ろせる。
#[tauri::command]
fn set_tray_tooltip(app: tauri::AppHandle, text: String) -> Result<(), String> {
	if let Some(tray) = app.tray_by_id(TRAY_ID) {
		tray
			.set_tooltip(Some(text))
			.map_err(|e| format!("トレイのツールチップ更新に失敗しました: {}", e))?;
	}
	Ok(())
}










// 右クリックメニューの「終了」から呼ぶ。トレイの終了と同じく、CloseRequested を経ずにプロセスを終えるため、ここで現在のウィンドウ配置を保存してから抜ける。保存しないと最後の移動・リサイズが次回起動へ残らない。
#[tauri::command]
fn quit_app(app: tauri::AppHandle) {
	romly_tauri_common::window_state::save(&app);
	app.exit(0);
}




// タイトルバーへ表示するアプリのバージョンを返すコマンド。文字列は tauri.conf.json 由来の PackageInfo から引くため、バージョンを変えてもここは追従する。トレイメニューの見出しと同じ出所にすることで、表示が二重管理にならないようにする。
#[tauri::command]
fn app_version(app: tauri::AppHandle) -> String {
	app.package_info().version.to_string()
}










// invoke の本文をバイト列として返す。生バイナリの本文はそのまま返し、JSON の本文は数値の配列ならバイト列に変換して返す。数値の配列でなければエラーを返す。
// フロントは生バイナリで送るが、Tauri は IPC のカスタムプロトコルへの送信が一度でも失敗すると、以降の invoke を postMessage で送るため、本文が JSON の数値の配列で届くことがある。
fn raw_body<'a>(request: &'a tauri::ipc::Request<'_>) -> Result<Cow<'a, [u8]>, String> {
	match request.body() {
		tauri::ipc::InvokeBody::Raw(bytes) => Ok(Cow::Borrowed(bytes)),
		tauri::ipc::InvokeBody::Json(value) => Vec::<u8>::deserialize(value)
			.map(Cow::Owned)
			.map_err(|_| "画像のバイト列が渡されていません".to_string()),
	}
}










// フロントが描いたグラフの PNG 画像を、保存ダイアログで選ばれたファイルへ書き込むコマンド。
// 画像は invoke の生バイナリで、既定のファイル名は x-file-name ヘッダで受け取る。保存したら true、ダイアログが取り消されたら false を返す。
#[tauri::command]
async fn save_image(
	window: tauri::WebviewWindow,
	request: tauri::ipc::Request<'_>,
) -> Result<bool, String> {
	let png = raw_body(&request)?;
	let file_name = request
		.headers()
		.get("x-file-name")
		.and_then(|v| v.to_str().ok())
		.unwrap_or("image.png");
	let Some(mut path) = pick_save_path(&window, file_name).await? else {
		return Ok(false);
	};

	// 拡張子を消して名前を付けられた場合も PNG と分かるよう、拡張子が無ければ .png を補う。
	if path.extension().is_none() {
		path.set_extension("png");
	}
	fs::write(&path, png).map_err(|e| format!("画像の保存に失敗しました: {}", e))?;
	Ok(true)
}










// PNG 画像の保存先を保存ダイアログで選ばせ、選ばれたパスを返す。file_name は既定のファイル名。取り消されたら None を返す。
// ダイアログは window を親にして開く。async コマンドから非同期のダイアログとして開くため、表示中もメインスレッドを塞がない。
#[cfg(not(target_os = "macos"))]
async fn pick_save_path(
	window: &tauri::WebviewWindow,
	file_name: &str,
) -> Result<Option<PathBuf>, String> {
	let file = rfd::AsyncFileDialog::new()
		.set_parent(window)
		.set_file_name(file_name)
		.add_filter("PNG", &["png"])
		.save_file()
		.await;
	Ok(file.map(|file| file.path().to_path_buf()))
}










// PNG 画像の保存先を保存ダイアログで選ばせ、選ばれたパスを返す。file_name は既定のファイル名。取り消されたら None を返す。
// macOS では、rfd の非同期のダイアログはウィンドウに付くシートとして開かれるが、このアプリのウィンドウではシートが表示されず結果も返らない。そのため親を指定せず、独立したモーダルのダイアログとして開く。表示中はメインウィンドウを操作できない。
// rfd の同期のダイアログは閉じられるまで呼び出したスレッドを待たせるため、ブロッキング用のスレッドから呼ぶ。
#[cfg(target_os = "macos")]
async fn pick_save_path(
	_window: &tauri::WebviewWindow,
	file_name: &str,
) -> Result<Option<PathBuf>, String> {
	let file_name = file_name.to_string();
	tauri::async_runtime::spawn_blocking(move || {
		rfd::FileDialog::new()
			.set_file_name(file_name)
			.add_filter("PNG", &["png"])
			.save_file()
	})
	.await
	.map_err(|e| format!("保存ダイアログを開けませんでした: {}", e))
}










// フロントが描いたグラフの PNG 画像をクリップボードへ置くコマンド。画像は invoke の生バイナリで受け取る。
// クリップボードへは展開した画素も置くため、PNG を展開してから set_clipboard_image へ渡す。
#[tauri::command]
async fn copy_image(
	window: tauri::WebviewWindow,
	request: tauri::ipc::Request<'_>,
) -> Result<(), String> {
	let png = raw_body(&request)?;
	let pixmap = tiny_skia::Pixmap::decode_png(&png)
		.map_err(|e| format!("画像の展開に失敗しました: {}", e))?;
	set_clipboard_image(&window, &png, &pixmap)
}










// クリップボードの中身を画像に置き換える。PNG を読めるアプリと DIB しか読めないアプリの両方へ貼り付けられるよう、PNG 形式には png をそのまま、CF_DIBV5 形式には pixmap の画素を置く。
// クリップボードはメインウィンドウを所有者にして開く。所有者無し(OpenClipboard(NULL))で開くと、EmptyClipboard が所有者を NULL にし、SetClipboardData が ERROR_CLIPBOARD_NOT_OPEN で失敗することがあるため。
// 画素の並べ替えはこの関数を呼んだスレッドで済ませ、クリップボードの開閉と書き込みは、Win32 のアプリがクリップボードを扱う通例に合わせて、所有者のウィンドウのスレッド(メインスレッド)で行う。
#[cfg(windows)]
fn set_clipboard_image(
	window: &tauri::WebviewWindow,
	png: &[u8],
	pixmap: &tiny_skia::Pixmap,
) -> Result<(), String> {
	let dib = dibv5_from_pixmap(pixmap);
	let png = png.to_vec();
	// HWND は生ポインタで Send でないため、整数にしてメインスレッドへ渡す。
	let hwnd = window
		.hwnd()
		.map_err(|e| format!("ウィンドウハンドルの取得に失敗しました: {}", e))?
		.0 as isize;
	let (tx, rx) = std::sync::mpsc::channel();
	window
		.run_on_main_thread(move || {
			let _ = tx.send(write_clipboard_image(hwnd, &png, &dib));
		})
		.map_err(|e| format!("クリップボードへの書き込みを始められませんでした: {}", e))?;
	rx.recv()
		.map_err(|_| "クリップボードへの書き込みの結果を受け取れませんでした".to_string())?
}










// クリップボードを開く試行回数。他のアプリが一時的に開いていると失敗するため、clipboard-win が 5ms 間隔でやり直す。
#[cfg(windows)]
const CLIPBOARD_OPEN_ATTEMPTS: usize = 10;

// hwnd のウィンドウを所有者にしてクリップボードを開き、中身を PNG 形式の png と CF_DIBV5 形式の dib に置き換える。
// 貼り付ける側が先に見つけた形式を使うことがあるため、元の画像そのものである PNG を先に置く。
#[cfg(windows)]
fn write_clipboard_image(hwnd: isize, png: &[u8], dib: &[u8]) -> Result<(), String> {
	let png_format = clipboard_win::register_format("PNG")
		.ok_or_else(|| "PNG のクリップボード形式を登録できませんでした".to_string())?;
	let _clipboard = clipboard_win::Clipboard::new_attempts_for(
		hwnd as *mut std::ffi::c_void,
		CLIPBOARD_OPEN_ATTEMPTS,
	)
	.map_err(|e| format!("クリップボードを開けませんでした: {}", e))?;
	clipboard_win::empty().map_err(|e| format!("クリップボードを空にできませんでした: {}", e))?;
	clipboard_win::raw::set_without_clear(png_format.get(), png)
		.map_err(|e| format!("PNG 形式の画像をクリップボードへ置けませんでした: {}", e))?;
	clipboard_win::raw::set_without_clear(clipboard_win::formats::CF_DIBV5, dib)
		.map_err(|e| format!("DIB 形式の画像をクリップボードへ置けませんでした: {}", e))?;
	Ok(())
}










// tiny-skia の画像を CF_DIBV5 形式のバイト列(BITMAPV5HEADER と画素列)にする。
// 画素はストレートアルファの B,G,R,A の順で、行は下から上へ並べる。高さを負にして行を上から並べる指定もあるが、それを読めないアプリがあるため使わない。
#[cfg(windows)]
fn dibv5_from_pixmap(pixmap: &tiny_skia::Pixmap) -> Vec<u8> {
	// BITMAPV5HEADER の大きさと、その中で使う定数。
	const HEADER_SIZE: u32 = 124;
	const BI_BITFIELDS: u32 = 3;
	const LCS_SRGB: u32 = 0x7352_4742;
	const LCS_GM_IMAGES: u32 = 4;

	let width = pixmap.width();
	let height = pixmap.height();
	let image_size = width * height * 4;
	let mut dib = Vec::with_capacity((HEADER_SIZE + image_size) as usize);
	dib.extend_from_slice(&HEADER_SIZE.to_le_bytes()); // bV5Size
	dib.extend_from_slice(&(width as i32).to_le_bytes()); // bV5Width
	dib.extend_from_slice(&(height as i32).to_le_bytes()); // bV5Height。正の値は行が下から上へ並ぶことを表す
	dib.extend_from_slice(&1u16.to_le_bytes()); // bV5Planes
	dib.extend_from_slice(&32u16.to_le_bytes()); // bV5BitCount
	dib.extend_from_slice(&BI_BITFIELDS.to_le_bytes()); // bV5Compression
	dib.extend_from_slice(&image_size.to_le_bytes()); // bV5SizeImage
	dib.extend_from_slice(&[0; 16]); // bV5XPelsPerMeter・bV5YPelsPerMeter・bV5ClrUsed・bV5ClrImportant
	dib.extend_from_slice(&0x00ff_0000u32.to_le_bytes()); // bV5RedMask
	dib.extend_from_slice(&0x0000_ff00u32.to_le_bytes()); // bV5GreenMask
	dib.extend_from_slice(&0x0000_00ffu32.to_le_bytes()); // bV5BlueMask
	dib.extend_from_slice(&0xff00_0000u32.to_le_bytes()); // bV5AlphaMask
	dib.extend_from_slice(&LCS_SRGB.to_le_bytes()); // bV5CSType
	dib.extend_from_slice(&[0; 48]); // bV5Endpoints(36B)・bV5GammaRed・bV5GammaGreen・bV5GammaBlue(各4B)
	dib.extend_from_slice(&LCS_GM_IMAGES.to_le_bytes()); // bV5Intent
	dib.extend_from_slice(&[0; 12]); // bV5ProfileData・bV5ProfileSize・bV5Reserved
	debug_assert_eq!(dib.len(), HEADER_SIZE as usize);

	for row in pixmap.pixels().chunks_exact(width as usize).rev() {
		for px in row {
			let c = px.demultiply();
			dib.extend_from_slice(&[c.blue(), c.green(), c.red(), c.alpha()]);
		}
	}
	dib
}










// クリップボードの中身を画像に置き換える。arboard へは乗算済みでない RGBA の画素列で渡す。
#[cfg(not(windows))]
fn set_clipboard_image(
	_window: &tauri::WebviewWindow,
	_png: &[u8],
	pixmap: &tiny_skia::Pixmap,
) -> Result<(), String> {
	let image = arboard::ImageData {
		width: pixmap.width() as usize,
		height: pixmap.height() as usize,
		bytes: demultiply_rgba(pixmap).into(),
	};
	arboard::Clipboard::new()
		.and_then(|mut clipboard| clipboard.set_image(image))
		.map_err(|e| format!("クリップボードへのコピーに失敗しました: {}", e))
}










// SNS の投稿画面を、本文 text を入れた状態で既定のブラウザに開くコマンド。service は "x"・"threads"・"misskey" のいずれかで、"misskey" は host に投稿画面を開くサーバーを受け取る。
// 投稿画面へは URL で画像を渡せないため、画像はフロントが先にクリップボードへ置いておく。
#[tauri::command]
fn open_share_page(service: String, host: Option<String>, text: String) -> Result<(), String> {
	let url = share_page_url(&service, host.as_deref(), &text)?;
	open::that_detached(url).map_err(|e| format!("ブラウザの起動に失敗しました: {}", e))
}










// SNS の投稿画面の URL を、本文 text を入れて組み立てる。service と host は open_share_page と同じ。
fn share_page_url(service: &str, host: Option<&str>, text: &str) -> Result<String, String> {
	let base = match service {
		"x" => "https://x.com/intent/tweet".to_string(),
		"threads" => "https://www.threads.com/intent/post".to_string(),
		"misskey" => format!("https://{}/share", share_host(host.unwrap_or(""))?),
		_ => return Err(format!("未知の共有先です: {}", service)),
	};
	// 空白は + ではなく %20 にする。+ を空白と読むかは受け取る側次第のため、どの投稿画面でも同じに読める形にそろえる。
	let encoded = percent_encoding::utf8_percent_encode(text, percent_encoding::NON_ALPHANUMERIC);
	Ok(format!("{}?text={}", base, encoded))
}










// 設定に入力されたサーバーの指定から、ホスト名(ポートの指定があればそれも)を取り出す。"misskey.io" のようなホスト名のほか、"https://misskey.io/@user" のような URL も受け付ける。
fn share_host(input: &str) -> Result<String, String> {
	let trimmed = input.trim();
	if trimmed.is_empty() {
		return Err("サーバーが設定されていません".to_string());
	}
	let with_scheme = if trimmed.contains("://") {
		trimmed.to_string()
	} else {
		format!("https://{}", trimmed)
	};
	let url = tauri::Url::parse(&with_scheme)
		.map_err(|_| format!("サーバーの指定を解釈できません: {}", trimmed))?;
	let host = url
		.host_str()
		.filter(|h| !h.is_empty())
		.ok_or_else(|| format!("サーバーの指定を解釈できません: {}", trimmed))?;
	match url.port() {
		Some(port) => Ok(format!("{}:{}", host, port)),
		None => Ok(host.to_string()),
	}
}










// 指定のヘッダの値を、パーセントエンコードを解いた文字列にして返す。ヘッダが無ければ空文字列を返す。ヘッダの値には ASCII しか使えないため、日本語を含む文言はフロントがパーセントエンコードして送る。
fn header_text(request: &tauri::ipc::Request<'_>, name: &str) -> Result<String, String> {
	let Some(value) = request.headers().get(name) else {
		return Ok(String::new());
	};
	let value = value
		.to_str()
		.map_err(|_| format!("{} ヘッダを読めませんでした", name))?;
	percent_encoding::percent_decode_str(value)
		.decode_utf8()
		.map(|s| s.into_owned())
		.map_err(|_| format!("{} ヘッダを読めませんでした", name))
}










// フロントが描いたグラフの PNG 画像を、OS の共有シート(Windows の共有 UI・macOS の共有メニュー)で共有するコマンド。
// 画像は invoke の生バイナリで受け取り、共有シートへはファイルとして渡すため、アプリのキャッシュディレクトリへ書き出してから渡す。
// ヘッダで受け取るもの: x-file-name は書き出すファイル名、x-share-title と x-share-text は共有する題名と本文(パーセントエンコード)、x-anchor は共有メニューを出す位置で、ウィンドウの表示領域の左上を原点とする CSS ピクセルの "x,y,幅,高さ"。
#[tauri::command]
async fn share_image(
	window: tauri::WebviewWindow,
	request: tauri::ipc::Request<'_>,
) -> Result<(), String> {
	let png = raw_body(&request)?;
	let file_name = request
		.headers()
		.get("x-file-name")
		.and_then(|v| v.to_str().ok())
		.unwrap_or("image.png");
	let title = header_text(&request, "x-share-title")?;
	let text = header_text(&request, "x-share-text")?;
	let anchor = parse_anchor(&header_text(&request, "x-anchor")?);
	let path = write_share_file(window.app_handle(), file_name, &png)?;
	show_share_sheet(&window, path, title, text, anchor)
}










// "x,y,幅,高さ" 形式の位置を [x, y, 幅, 高さ] にする。解釈できない成分は 0 とみなす。
fn parse_anchor(text: &str) -> [f64; 4] {
	let mut anchor = [0.0; 4];
	for (slot, part) in anchor.iter_mut().zip(text.split(',')) {
		*slot = part.trim().parse().unwrap_or(0.0);
	}
	anchor
}










// 共有シートへ渡す画像を、アプリのキャッシュディレクトリの share フォルダへ書き出してパスを返す。
// 共有先のアプリは共有シートを閉じた後でもファイルを読みに来ることがあるため、書き出したファイルはすぐには消さず、次に共有する時に前回までのものを消す。
fn write_share_file(
	app: &tauri::AppHandle,
	file_name: &str,
	png: &[u8],
) -> Result<PathBuf, String> {
	let dir = app
		.path()
		.app_cache_dir()
		.map_err(|e| format!("キャッシュディレクトリを得られませんでした: {}", e))?
		.join("share");
	if let Ok(entries) = fs::read_dir(&dir) {
		for entry in entries.flatten() {
			let _ = fs::remove_file(entry.path());
		}
	}
	fs::create_dir_all(&dir).map_err(|e| format!("ディレクトリの作成に失敗しました: {}", e))?;

	// ファイル名はヘッダで受け取るため、ディレクトリの部分を除き、share フォルダの外を指せないようにする。
	let name = Path::new(file_name)
		.file_name()
		.ok_or_else(|| "共有する画像のファイル名が不正です".to_string())?;
	let path = dir.join(name);
	fs::write(&path, png).map_err(|e| format!("共有する画像の書き出しに失敗しました: {}", e))?;
	Ok(path)
}










// Windows の共有 UI を開き、path の画像と本文 text を渡す。共有 UI の表示はウィンドウのスレッド(メインスレッド)で行う必要があるため、そちらへ回して結果を待つ。anchor は使わない(共有 UI の位置は OS が決める)。
#[cfg(windows)]
fn show_share_sheet(
	window: &tauri::WebviewWindow,
	path: PathBuf,
	title: String,
	text: String,
	_anchor: [f64; 4],
) -> Result<(), String> {
	// HWND は生ポインタで Send でないため、整数にしてメインスレッドへ渡す。
	let hwnd = window
		.hwnd()
		.map_err(|e| format!("ウィンドウハンドルの取得に失敗しました: {}", e))?
		.0 as isize;
	let app = window.app_handle().clone();
	let (tx, rx) = std::sync::mpsc::channel();
	window
		.run_on_main_thread(move || {
			let result = show_windows_share_ui(app, hwnd, &path, &title, &text)
				.map_err(|e| format!("共有 UI を開けませんでした: {}", e));
			let _ = tx.send(result);
		})
		.map_err(|e| format!("共有 UI の表示を始められませんでした: {}", e))?;
	rx.recv()
		.map_err(|_| "共有 UI の表示の結果を受け取れませんでした".to_string())?
}










// 共有 UI へ渡すデータを用意する DataRequested ハンドラの登録。DataTransferManager はウィンドウごとに1つで登録が積み重なるため、共有のたびに前回の登録を外してから登録し直す。
#[cfg(windows)]
static SHARE_REQUEST_TOKEN: Mutex<Option<i64>> = Mutex::new(None);

// hwnd のウィンドウに Windows の共有 UI を開く。共有 UI がデータを求めてきたら、fill_share_data で題名 title・本文 text と path の画像を渡す。
// 共有 UI を開いている間は SHARE_UI_OPEN を立て、フォーカスを失ってもウィンドウを隠さないようにする。
#[cfg(windows)]
fn show_windows_share_ui(
	app: tauri::AppHandle,
	hwnd: isize,
	path: &Path,
	title: &str,
	text: &str,
) -> windows::core::Result<()> {
	use windows::core::{AgileReference, HSTRING};
	use windows::ApplicationModel::DataTransfer::{DataRequestedEventArgs, DataTransferManager};
	use windows::Foundation::TypedEventHandler;
	use windows::Storage::StorageFile;
	use windows::Win32::Foundation::HWND;
	use windows::Win32::UI::Shell::IDataTransferManagerInterop;

	let hwnd = HWND(hwnd as *mut std::ffi::c_void);
	let file = StorageFile::GetFileFromPathAsync(&HSTRING::from(path))?.get()?;
	// StorageFile は Send でなく、Send を求めるハンドラへそのまま持ち込めないため、AgileReference に包んでハンドラの中で取り出す。
	let file = AgileReference::new(&file)?;
	let title = HSTRING::from(title);
	let text = HSTRING::from(text);

	let interop = windows::core::factory::<DataTransferManager, IDataTransferManagerInterop>()?;
	let manager: DataTransferManager = unsafe { interop.GetForWindow(hwnd)? };
	let mut token = SHARE_REQUEST_TOKEN
		.lock()
		.unwrap_or_else(|e| e.into_inner());
	if let Some(previous) = token.take() {
		let _ = manager.RemoveDataRequested(previous);
	}
	let handler =
		TypedEventHandler::<DataTransferManager, DataRequestedEventArgs>::new(move |_, args| {
			let result = args
				.ok()
				.and_then(|args| fill_share_data(args, &file, &title, &text));
			// ここでの失敗は共有 UI へ返すだけでは記録が残らず、後から原因を追えないため、エラーログへ残す。
			// 共有は続けられないため、隠さない扱いも解く。
			if let Err(e) = &result {
				SHARE_UI_OPEN.store(false, Ordering::Relaxed);
				log_error(
					&app,
					&format!("共有 UI へ渡すデータの用意に失敗しました: {}", e),
				);
			}
			result
		});
	*token = Some(manager.DataRequested(&handler)?);

	SHARE_UI_OPEN.store(true, Ordering::Relaxed);
	let shown = unsafe { interop.ShowShareUIForWindow(hwnd) };
	if shown.is_err() {
		SHARE_UI_OPEN.store(false, Ordering::Relaxed);
	}
	shown
}










// 共有 UI が求めてきたデータ(args)に、題名 title・本文 text と、file の画像をビットマップとファイルの両方で入れる。共有先のアプリによって受け取れる形式が違うため。
// 共有が終わった時と取り消された時に SHARE_UI_OPEN を落とすよう、その通知も受け取る。
#[cfg(windows)]
fn fill_share_data(
	args: &windows::ApplicationModel::DataTransfer::DataRequestedEventArgs,
	file: &windows::core::AgileReference<windows::Storage::StorageFile>,
	title: &windows::core::HSTRING,
	text: &windows::core::HSTRING,
) -> windows::core::Result<()> {
	use windows::core::{IInspectable, Interface};
	use windows::ApplicationModel::DataTransfer::{DataPackage, ShareCompletedEventArgs};
	use windows::Foundation::TypedEventHandler;
	use windows::Storage::IStorageItem;
	use windows::Storage::Streams::RandomAccessStreamReference;

	let data = args.Request()?.Data()?;
	// 通知を受け取れない Windows でも共有はできるよう、登録の失敗は無視する。
	// その場合はウィンドウがフォーカスを取り戻した時に SHARE_UI_OPEN を落とす。
	let _ = data.ShareCompleted(
		&TypedEventHandler::<DataPackage, ShareCompletedEventArgs>::new(|_, _| {
			SHARE_UI_OPEN.store(false, Ordering::Relaxed);
			Ok(())
		}),
	);
	let _ = data.ShareCanceled(&TypedEventHandler::<DataPackage, IInspectable>::new(
		|_, _| {
			SHARE_UI_OPEN.store(false, Ordering::Relaxed);
			Ok(())
		},
	));

	data.Properties()?.SetTitle(title)?;
	data.SetText(text)?;
	let file = file.resolve()?;
	data.SetBitmap(&RandomAccessStreamReference::CreateFromFile(&file)?)?;
	let items = windows_collections::IIterable::<IStorageItem>::from(vec![Some(
		file.cast::<IStorageItem>()?,
	)]);
	data.SetStorageItemsReadOnly(&items)?;
	Ok(())
}










// macOS の共有メニュー(NSSharingServicePicker)を開き、path の画像と本文 text を渡す。AppKit はメインスレッドでしか扱えないため、そちらへ回して結果を待つ。
// メニューは anchor(ウィンドウの表示領域の左上を原点とする CSS ピクセルの [x, y, 幅, 高さ])の下に出す。題名は共有メニューに渡す先が無いため使わない。
#[cfg(target_os = "macos")]
fn show_share_sheet(
	window: &tauri::WebviewWindow,
	path: PathBuf,
	_title: String,
	text: String,
	anchor: [f64; 4],
) -> Result<(), String> {
	// NSView のポインタは Send でないため、整数にしてメインスレッドへ渡す。
	let view = window
		.ns_view()
		.map_err(|e| format!("ウィンドウのビューの取得に失敗しました: {}", e))? as usize;
	let (tx, rx) = std::sync::mpsc::channel();
	window
		.run_on_main_thread(move || {
			let _ = tx.send(show_mac_share_picker(view, &path, &text, anchor));
		})
		.map_err(|e| format!("共有メニューの表示を始められませんでした: {}", e))?;
	rx.recv()
		.map_err(|_| "共有メニューの表示の結果を受け取れませんでした".to_string())?
}










// 表示中の共有メニュー。AppKit が表示を終える前に解放されないよう、次に共有するまで持っておく。メインスレッドでしか触らない。
#[cfg(target_os = "macos")]
thread_local! {
	static SHARE_PICKER: std::cell::RefCell<Option<objc2::rc::Retained<objc2_app_kit::NSSharingServicePicker>>> =
		const { std::cell::RefCell::new(None) };
}

// view の NSView を基準に、anchor の位置の下へ共有メニューを開く。メインスレッドで呼ぶこと。
#[cfg(target_os = "macos")]
fn show_mac_share_picker(
	view: usize,
	path: &Path,
	text: &str,
	anchor: [f64; 4],
) -> Result<(), String> {
	use objc2::runtime::AnyObject;
	use objc2::AllocAnyThread;
	use objc2_app_kit::{NSSharingServicePicker, NSView};
	use objc2_foundation::{NSArray, NSPoint, NSRect, NSRectEdge, NSSize, NSString, NSURL};

	let url = NSURL::from_file_path(path)
		.ok_or_else(|| "共有する画像のパスを URL にできませんでした".to_string())?;
	let text = NSString::from_str(text);
	let items: [&AnyObject; 2] = [&url, &text];
	let items = NSArray::from_slice(&items);
	let picker =
		unsafe { NSSharingServicePicker::initWithItems(NSSharingServicePicker::alloc(), &items) };

	// SAFETY: view は tauri が返したメインウィンドウの NSView のポインタで、この関数はメインスレッドで呼ばれる。
	let view: &NSView = unsafe { &*(view as *const NSView) };
	// anchor は表示領域の上端からの位置。NSView の座標系は既定では下端が原点なので、反転していないビューでは上下を入れ替える。メニューは見た目の下側に出したいため、出す辺も座標系に合わせて選ぶ。
	let [x, y, width, height] = anchor;
	let (y, edge) = if view.isFlipped() {
		(y, NSRectEdge::MaxY)
	} else {
		(view.bounds().size.height - y - height, NSRectEdge::MinY)
	};
	let rect = NSRect::new(NSPoint::new(x, y), NSSize::new(width, height));
	picker.showRelativeToRect_ofView_preferredEdge(rect, view, edge);
	SHARE_PICKER.with(|slot| *slot.borrow_mut() = Some(picker));
	Ok(())
}










// Windows・macOS 以外では共有シートに対応しない。
#[cfg(not(any(windows, target_os = "macos")))]
fn show_share_sheet(
	_window: &tauri::WebviewWindow,
	_path: PathBuf,
	_title: String,
	_text: String,
	_anchor: [f64; 4],
) -> Result<(), String> {
	Err("このプラットフォームでは共有シートに対応していません".to_string())
}










// メインウィンドウを表示して前面に出す。トレイからの復帰に使う。
fn show_main_window(app: &tauri::AppHandle) {
	if let Some(window) = app.get_webview_window("main") {
		let _ = window.show();
		let _ = window.set_focus();
	}
}










// ウィンドウの現在の配置を保存してからトレイへ畳み、畳んだことをフロントへ hidden-to-tray で知らせる。
fn hide_to_tray(window: &tauri::Window) {
	romly_tauri_common::window_state::save(window.app_handle());
	let _ = window.hide();
	let _ = window.app_handle().emit("hidden-to-tray", ());
}




// 自動起動のランチャから起動されたかを、起動引数に --autostart が含まれるかで判定する。ログイン時の自動起動はウィンドウを出さずトレイのみで常駐させ、手動起動と区別するために使う。自動起動を仕込む側は、登録する起動コマンドへ --autostart を付ける。
fn launched_at_startup() -> bool {
	std::env::args().any(|arg| arg == "--autostart")
}










// 設定ビューを開く。メインウィンドウ内で表示を切り替える方式のため、窓を前面に出してからフロントへ設定ビューへ移る合図を送る。窓を隠している状態からトレイ経由で開く場合にも前面化が要る。
fn open_settings(app: &tauri::AppHandle) {
	show_main_window(app);
	let _ = app.emit("open-settings", ());
}




// macOS のアプリメニューの「更新」から呼ぶ。窓を前面に出してからフロントへ再取得の合図を送り、フロントの refresh(get_usage 経由の再取得と履歴・アイコンの更新)を起こす。窓を隠した状態から呼んでも結果が見えるよう、設定を開く経路と同じく前面化を伴う。
#[cfg(target_os = "macos")]
fn trigger_refresh(app: &tauri::AppHandle) {
	show_main_window(app);
	let _ = app.emit("trigger-refresh", ());
}










// 配色定数の [R, G, B, A] バイト列を tiny-skia の色へ変換する。色定数は素のバイト列で持つため、描画へ渡す手前でこの関数を通す。
fn icon_color(rgba: [u8; 4]) -> tiny_skia::Color {
	tiny_skia::Color::from_rgba8(rgba[0], rgba[1], rgba[2], rgba[3])
}




// トレイへ描く円グラフの色を消費%から決める。消費%の閾値で ICON_GAUGE_LOW / MID / HIGH を選び、枠が逼迫するほど警戒色へ寄せる。
fn gauge_color(pct: f32) -> tiny_skia::Color {
	if pct >= 80.0 {
		icon_color(ICON_GAUGE_HIGH)
	} else if pct >= 50.0 {
		icon_color(ICON_GAUGE_MID)
	} else {
		icon_color(ICON_GAUGE_LOW)
	}
}










// トレイアイコンの寸法を調整する定数。いずれも辺長に対する比率(0.0〜0.5)で、小さい寸法でも比率が保たれる。値を変えてビルドし直すと見た目へ反映される。

// 外周リングの外側に空ける余白(小さいほどリングが大きい)
const ICON_RING_MARGIN: f32 = 0.00;
// 外周リング(週間 Fable 枠)の帯の太さ
const ICON_RING_THICKNESS: f32 = 0.08;
// 外周リングと内側リングの間の隙間
const ICON_RING_GAP: f32 = 0.02;
// 内側リング(週間全モデル枠)の帯の太さ
const ICON_RING2_THICKNESS: f32 = 0.12;
// 内側リングの内縁と中央円の間の隙間。
const ICON_INNER_GAP: f32 = 0.03;

// 中央の円(5時間枠)の消費%の見せ方を選ぶ。CenterStyle::Fill は下から上へ水位のように塗り上げる方式、CenterStyle::Pie は12時起点・時計回りの扇形(円グラフ)方式。
const ICON_CENTER_STYLE: CenterStyle = CenterStyle::Pie;



// トレイアイコンの配色。状態を表す色はテーマに追従させず固定値にする。
// いずれも [R, G, B, A] のバイト列で、末尾の A は不透明度(0〜255)。使う側は icon_color で tiny-skia の色へ変換する。

// ゲージ一式の背後に敷く下地円。タスクバーの地色やテーマ色にアイコンが同化して見えなくならないよう、ゲージの背後を覆って図形を浮かせる。A を下げると下地が薄くなる。
const ICON_BACKDROP_COLOR: [u8; 4] = [0, 0, 0, 200];
// 空きを示すトラック。黒い下地の上に乗せて空き部分を示す不透明の灰。外周リングのトラックと中央円の容器に共通で使う。
const ICON_TRACK_COLOR: [u8; 4] = [98, 98, 98, 255];
// 消費%ごとのゲージ色。枠が逼迫するほど警戒色へ寄せる。50%未満は LOW、50%以上80%未満は MID、80%以上は HIGH を使う。
const ICON_GAUGE_LOW: [u8; 4] = [51, 248, 159, 255];
const ICON_GAUGE_MID: [u8; 4] = [246, 180, 48, 255];
const ICON_GAUGE_HIGH: [u8; 4] = [247, 113, 98, 255];



// ICON_CENTER_STYLE で選ばれていない側の variant は値として構築されず dead_code 警告が出るが、切り替え用に両方を常に残すため許容する。
#[allow(dead_code)]
#[derive(Clone, Copy, PartialEq)]
enum CenterStyle {
	Fill,
	Pie,
}



// 帯の中央を通る半径 ring_mid・太さ thickness のリングゲージを1本描く。まず薄い灰の背景トラックを全周に敷き、value があれば消費%ぶんの弧を12時(-90度)起点・時計回りに重ねる。tiny-skia に弧の基本図形が無いため、約2度刻みの折れ線を帯の太さへ太らせてリングにする。線端は角(Butt)で切って弧の長さを消費%ぴったりに合わせる。丸めると両端が帯の太さの半分ぶん膨らみ、実際より多い消費量に見えてしまう。
fn draw_ring_gauge(pixmap: &mut tiny_skia::Pixmap, cx: f32, cy: f32, ring_mid: f32, thickness: f32, value: Option<f32>) {
	let stroke = tiny_skia::Stroke { width: thickness, line_cap: tiny_skia::LineCap::Butt, ..Default::default() };

	// 背景トラック(全周)。
	let mut tb = tiny_skia::PathBuilder::new();
	tb.push_circle(cx, cy, ring_mid);
	if let Some(track_path) = tb.finish() {
		let mut paint = tiny_skia::Paint::default();
		paint.anti_alias = true;
		paint.set_color(icon_color(ICON_TRACK_COLOR));
		pixmap.stroke_path(&track_path, &paint, &stroke, tiny_skia::Transform::identity(), None);
	}

	// 消費%ぶんの弧。
	if let Some(v) = value {
		let v = v.clamp(0.0, 100.0);
		if v > 0.0 {
			let sweep = v / 100.0 * std::f32::consts::TAU;
			let start = -std::f32::consts::FRAC_PI_2;
			let steps = ((sweep / (std::f32::consts::PI / 90.0)).ceil() as i32).max(1);
			let mut ab = tiny_skia::PathBuilder::new();
			for i in 0..=steps {
				let a = start + sweep * (i as f32 / steps as f32);
				let x = cx + ring_mid * a.cos();
				let y = cy + ring_mid * a.sin();
				if i == 0 {
					ab.move_to(x, y);
				} else {
					ab.line_to(x, y);
				}
			}
			if let Some(arc) = ab.finish() {
				let mut paint = tiny_skia::Paint::default();
				paint.anti_alias = true;
				paint.set_color(gauge_color(v));
				pixmap.stroke_path(&arc, &paint, &stroke, tiny_skia::Transform::identity(), None);
			}
		}
	}
}










// 指定の辺長(px)で、2本のリングゲージと中央の円ゲージを一枚に描き、ストレートアルファの RGBA バイト列を返す。最外周のリングは週間 Fable 枠(week_fable)、内側のリングは週間全モデル枠(week)の消費%を、それぞれ12時方向から時計回りの弧で表す。中央の円はセッション(5時間枠, session)の消費%を表し、ICON_CENTER_STYLE で下から上への塗り上げ(Fill)か扇形の円グラフ(Pie)かを選ぶ。値の無い枠は薄い灰のトラック・容器だけを残す。tiny-skia の画素は乗算済みアルファのため、CreateIcon が前提とするストレートアルファへ戻してから返す。
fn render_gauge_rgba(size: u32, session: Option<f32>, week: Option<f32>, week_fable: Option<f32>) -> Vec<u8> {
	let s = size as f32;
	let mut pixmap = tiny_skia::Pixmap::new(size, size).expect("ゲージ用 Pixmap の確保に失敗しました");

	let cx = s / 2.0;
	let cy = s / 2.0;

	// 外周リング(週間 Fable 枠)。余白を切り詰めて範囲一杯まで広げ、帯は控えめに細くして内側へ余地を残す。
	let margin = (s * ICON_RING_MARGIN).max(0.5);
	let outer = s / 2.0 - margin;
	let thickness = (s * ICON_RING_THICKNESS).max(1.5);

	// 内側リング(週間全モデル枠)。外周リングの内縁からリング間の隙間ぶん離す。ring2_outer は帯の外縁の半径。
	let ring_gap = (s * ICON_RING_GAP).max(0.5);
	let thickness2 = (s * ICON_RING2_THICKNESS).max(1.5);
	let ring2_outer = outer - thickness - ring_gap;

	// 中央の塗り上がり円。内側リングの内縁から少し離し、独立した円に見せる。
	let gap = (s * ICON_INNER_GAP).max(0.5);
	let inner_r = (ring2_outer - thickness2 - gap).max(1.0);

	// タスクバーの地色から切り離すための下地円。最初に敷くことでゲージ一式の背後に回し、外周リングの外縁(outer)へ半径を合わせて全体を一つの円形へ収める。
	let mut bb = tiny_skia::PathBuilder::new();
	bb.push_circle(cx, cy, outer);
	if let Some(backdrop) = bb.finish() {
		let mut paint = tiny_skia::Paint::default();
		paint.anti_alias = true;
		paint.set_color(icon_color(ICON_BACKDROP_COLOR));
		pixmap.fill_path(&backdrop, &paint, tiny_skia::FillRule::Winding, tiny_skia::Transform::identity(), None);
	}

	// 外周リング(週間 Fable 枠)と内側リング(週間全モデル枠)。それぞれ帯の中央を通す半径を渡す。
	draw_ring_gauge(&mut pixmap, cx, cy, outer - thickness / 2.0, thickness, week_fable);
	draw_ring_gauge(&mut pixmap, cx, cy, ring2_outer - thickness2 / 2.0, thickness2, week);

	// 中央の円の容器(全体)。空き部分が見えるよう薄い灰で塗る。
	let mut cb = tiny_skia::PathBuilder::new();
	cb.push_circle(cx, cy, inner_r);
	let inner_circle = cb.finish();
	if let Some(circle) = inner_circle.as_ref() {
		let mut paint = tiny_skia::Paint::default();
		paint.anti_alias = true;
		paint.set_color(icon_color(ICON_TRACK_COLOR));
		pixmap.fill_path(circle, &paint, tiny_skia::FillRule::Winding, tiny_skia::Transform::identity(), None);
	}

	// セッション(5時間枠)の消費%を中央の円に表す。見せ方は ICON_CENTER_STYLE で切り替える。
	if let (Some(circle), Some(sess)) = (inner_circle.as_ref(), session) {
		let sess = sess.clamp(0.0, 100.0);
		if sess > 0.0 {
			let mut paint = tiny_skia::Paint::default();
			paint.anti_alias = true;
			paint.set_color(gauge_color(sess));
			match ICON_CENTER_STYLE {
				// 下から上へ塗り上げる。容器の円を、水位より下を覆う矩形のマスクで切り抜いて色を流し込む。水位の y は消費0%で円の下端(cy + inner_r)、100%で上端(cy - inner_r)に達する。
				CenterStyle::Fill => {
					let water_y = cy + inner_r * (1.0 - 2.0 * sess / 100.0);
					if let (Some(rect), Some(mut mask)) = (tiny_skia::Rect::from_xywh(0.0, water_y, s, s - water_y), tiny_skia::Mask::new(size, size)) {
						mask.fill_path(&tiny_skia::PathBuilder::from_rect(rect), tiny_skia::FillRule::Winding, true, tiny_skia::Transform::identity());
						pixmap.fill_path(circle, &paint, tiny_skia::FillRule::Winding, tiny_skia::Transform::identity(), Some(&mask));
					}
				}
				// 扇形の円グラフ。中心から12時方向へ伸ばし、消費%ぶんを時計回りに掃いた扇形を塗る。tiny-skia に弧の基本図形が無いため、弧の縁を約2度刻みの折れ線で近似する。
				CenterStyle::Pie => {
					let sweep = sess / 100.0 * std::f32::consts::TAU;
					let start = -std::f32::consts::FRAC_PI_2;
					let steps = ((sweep / (std::f32::consts::PI / 90.0)).ceil() as i32).max(1);
					let mut pb = tiny_skia::PathBuilder::new();
					pb.move_to(cx, cy);
					for i in 0..=steps {
						let a = start + sweep * (i as f32 / steps as f32);
						pb.line_to(cx + inner_r * a.cos(), cy + inner_r * a.sin());
					}
					pb.close();
					if let Some(wedge) = pb.finish() {
						pixmap.fill_path(&wedge, &paint, tiny_skia::FillRule::Winding, tiny_skia::Transform::identity(), None);
					}
				}
			}
		}
	}

	// 乗算済みアルファをストレートアルファへ戻し、R,G,B,A の順で詰め直す。
	let mut rgba = Vec::with_capacity((size * size * 4) as usize);
	for px in pixmap.pixels() {
		let c = px.demultiply();
		rgba.push(c.red());
		rgba.push(c.green());
		rgba.push(c.blue());
		rgba.push(c.alpha());
	}
	rgba
}



// トレイのバーンダウンが表す利用枠の窓長(ミリ秒)。セッションは5時間枠、週間は週次(全モデル)枠。窓の起点(リセット時刻から遡った時刻)の算出に使う。
const SESSION_WINDOW_MS: i64 = 5 * 3600 * 1000;
const WEEK_WINDOW_MS: i64 = 7 * 24 * 3600 * 1000;

// 直近ペースを見る窓(経過率)。この区間の区間傾きの中央値を直近の消費ペースとみなす。
const BURNDOWN_RECENT_FRAC: f32 = 0.25;
// 投影率の下限割合。直近ペースが落ちても累積平均ペースのこの割合は下回らせない。短い休止で投影が水平化するのを防ぐ。
const BURNDOWN_FLOOR_FRAC: f32 = 0.5;
// 投影を出すのに要る最小のデータ隔たり(経過率)。実測点の張る範囲がこれ未満の序盤は投影を控え、過大な早期枯渇判定を避ける。
const BURNDOWN_MIN_SPAN: f32 = 0.08;

// トレイのバーンダウンの固定色([R, G, B, A])。塗り面・実測線・投影線はペース色(gauge と共通の ICON_GAUGE_LOW/MID/HIGH)で塗るため、ここには理想線と現在ドットの色だけを持つ。
// 窓の始点(0%)からリセット(100%)を結ぶ理想の対角線。淡い基準線にする。
const BURN_IDEAL_COLOR: [u8; 4] = [150, 150, 150, 150];
// 実測線の先端に置く現在位置ドット。明るい印にする。
const BURN_NOW_COLOR: [u8; 4] = [240, 244, 252, 255];



// tiny-skia の乗算済みアルファの画素をストレートアルファへ戻し、R,G,B,A の順に並べたバイト列にして返す。
fn demultiply_rgba(pixmap: &tiny_skia::Pixmap) -> Vec<u8> {
	let mut rgba = Vec::with_capacity((pixmap.width() * pixmap.height() * 4) as usize);
	for px in pixmap.pixels() {
		let c = px.demultiply();
		rgba.push(c.red());
		rgba.push(c.green());
		rgba.push(c.blue());
		rgba.push(c.alpha());
	}
	rgba
}



// 角を半径 r で丸めた矩形のパスを作る。トレイのバーンダウンの下地に使う。四隅は制御点を角へ置く2次ベジェで丸める。
fn rounded_rect_path(x: f32, y: f32, w: f32, h: f32, r: f32) -> Option<tiny_skia::Path> {
	let r = r.min(w / 2.0).min(h / 2.0).max(0.0);
	let mut pb = tiny_skia::PathBuilder::new();
	pb.move_to(x + r, y);
	pb.line_to(x + w - r, y);
	pb.quad_to(x + w, y, x + w, y + r);
	pb.line_to(x + w, y + h - r);
	pb.quad_to(x + w, y + h, x + w - r, y + h);
	pb.line_to(x + r, y + h);
	pb.quad_to(x, y + h, x, y + h - r);
	pb.line_to(x, y + r);
	pb.quad_to(x, y, x + r, y);
	pb.close();
	pb.finish()
}



// リセット時刻文字列から壁時計成分を取り出す正規表現。日と時刻の区切りはカンマと " at " の双方を受け、分は省略されうる。タイムゾーン表記は表示ローカルと同じとみなして照合対象にしない。
static RE_RESET: LazyLock<Regex> = LazyLock::new(|| {
	Regex::new(r"(?i)([A-Za-z]{3})\s+(\d{1,2})(?:,\s*(\d{4}))?(?:,|\s+at)\s+(\d{1,2})(?::(\d{2}))?\s*(am|pm)").unwrap()
});



// 3文字の英語月名を1起点の月番号(1〜12)へ変換する。先頭を大文字・続く2字を小文字へ正規化してから引く。
fn month_index(name: &str) -> Option<u32> {
	const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
	let mut norm = String::with_capacity(3);
	for (i, c) in name.chars().take(3).enumerate() {
		if i == 0 {
			norm.extend(c.to_uppercase());
		} else {
			norm.extend(c.to_lowercase());
		}
	}
	MONTHS.iter().position(|m| *m == norm).map(|i| i as u32 + 1)
}



// リセット時刻文字列から (年, 月(1〜12), 日, 時(0〜23), 分) の壁時計成分を取り出す。
// "Jun 23, 4:10am ..." や "Jul 2 at 5:29am ..." の双方に対応し、分は省略されうる。
// 年は "Jan 2, 2027, 7pm ..." のように日の後ろに書かれている場合だけ Some になる。
// 範囲外の値は None として弾く。
fn parse_reset_components(reset: &str) -> Option<(Option<i32>, u32, u32, u32, u32)> {
	let caps = RE_RESET.captures(reset)?;
	let month = month_index(caps.get(1)?.as_str())?;
	let day: u32 = caps.get(2)?.as_str().parse().ok()?;
	let year: Option<i32> = match caps.get(3) {
		Some(y) => Some(y.as_str().parse().ok()?),
		None => None,
	};
	let mut hour: u32 = caps.get(4)?.as_str().parse().ok()?;
	let min: u32 = match caps.get(5) {
		Some(m) => m.as_str().parse().ok()?,
		None => 0,
	};
	let ap = caps.get(6)?.as_str().to_ascii_lowercase();
	if ap == "pm" && hour != 12 {
		hour += 12;
	}
	if ap == "am" && hour == 12 {
		hour = 0;
	}
	if day == 0 || day > 31 || hour > 23 || min > 59 {
		return None;
	}
	Some((year, month, day, hour, min))
}



// リセット時刻文字列を Unix ミリ秒へ解釈する。
// 文字列に年があれば、壁時計成分をその年の現地時間として組み立てる。
// 年が無ければ現在の年で組み立て、24時間以上過去へ落ちる場合は年境界とみなして翌年で組み直す。
// now_ms は現在時刻(Unixミリ秒)で、年が無い場合の年の決定と過去判定の基準に使う。
// 壁時計から現地の絶対時刻を得るには現地タイムゾーンの解決が要るため chrono の Local を通す。
fn parse_reset_ms(reset: &str, now_ms: i64) -> Option<i64> {
	use chrono::{Datelike, Local, TimeZone};

	let (year, month, day, hour, min) = parse_reset_components(reset)?;
	let now = Local.timestamp_millis_opt(now_ms).single()?;
	let build = |year: i32| -> Option<i64> {
		Local
			.with_ymd_and_hms(year, month, day, hour, min, 0)
			.earliest()
			.map(|dt| dt.timestamp_millis())
	};
	if let Some(year) = year {
		return build(year);
	}
	let when = build(now.year())?;
	if when < now_ms - 24 * 3600 * 1000 {
		return build(now.year() + 1);
	}
	Some(when)
}



// 線形投影の結果。end は投影線の終点(経過率, 使用%)で、枠を割る見込みならその手前(100%到達点)、割らなければリセット時点まで。枠を割らない場合の end の使用%が、リセット時点の投影使用%になる。hit_t は100%到達の経過率で、到達しないなら None。warn は到達がリセット前(hit_t<1)であること。
struct Projection {
	end: (f32, f32),
	hit_t: Option<f32>,
	warn: bool,
}



// 昇順済み配列の中央値を返す。要素数が偶数のときは中央2点の平均を取る。空なら None。
fn median(sorted: &[f32]) -> Option<f32> {
	if sorted.is_empty() {
		return None;
	}
	let m = sorted.len() / 2;
	if sorted.len() % 2 == 1 {
		Some(sorted[m])
	} else {
		Some((sorted[m - 1] + sorted[m]) / 2.0)
	}
}



// 実測点列(経過率, 使用%)から、現在地(f, used)以降の消費を線形に前方投影する。簡易版として、直近 BURNDOWN_RECENT_FRAC ぶんの区間傾きの中央値を消費率とし、累積平均ペースの一定割合で下支えする(短い休止で投影が寝るのを防ぐ)。実測点の張る範囲が狭い序盤は過大判定を避けるため投影を控えて None を返す。
fn project_linear(samples: &[(f32, f32)], f: f32, used: f32) -> Option<Projection> {
	if samples.len() < 2 || f <= 0.0 || f >= 1.0 {
		return None;
	}
	let first_t = samples.first()?.0;
	let last_t = samples.last()?.0;
	if last_t - first_t < BURNDOWN_MIN_SPAN {
		return None;
	}

	let r_avg = used / f;
	// 直近区間の傾きを集め、中央値を直近ペースとする。端点差分でなく分布の中央値にすることで、一時的な平坦区間に率が引きずられないようにする。
	let cutoff = f - BURNDOWN_RECENT_FRAC;
	let mut slopes: Vec<f32> = Vec::new();
	for pair in samples.windows(2) {
		let (t0, v0) = pair[0];
		let (t1, v1) = pair[1];
		if t1 < cutoff {
			continue;
		}
		let dt = t1 - t0;
		if dt > 0.0 {
			slopes.push((v1 - v0) / dt);
		}
	}
	slopes.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
	let rate = match median(&slopes) {
		Some(r) => r.max(BURNDOWN_FLOOR_FRAC * r_avg),
		None => r_avg,
	}
	.max(0.0);

	// used が100以上なら既に使い切りなので枯渇は現在地。それ未満は残容量を率で割って到達を見積もる。率が0なら到達しない。
	let hit_t = if used >= 100.0 {
		Some(f)
	} else if rate > 0.0 {
		Some(f + (100.0 - used) / rate)
	} else {
		None
	};
	let end_t = hit_t.map(|h| h.min(1.0)).unwrap_or(1.0);
	let end_v = used + rate * (end_t - f);
	let warn = hit_t.map(|h| h < 1.0).unwrap_or(false);
	Some(Projection { end: (end_t, end_v), hit_t, warn })
}



// 指定の幅・高さ(px)で、対象枠の簡易バーンダウンを Pixmap へ描く。理想の対角線・使用%の塗り面と実測線・線形投影・現在位置ドットを重ね、リセット前に枯渇する見込みなら枯渇点も打つ。塗り面と線と投影はペース(理想より先行か・枠を割りそうか)で ICON_GAUGE_LOW/MID/HIGH に色づける。samples は窓内の実測点を (経過率0〜1, 使用%0〜100) で古い順に並べ、末尾を現在地とする。空のときは背景と理想線だけを描く。
fn draw_burndown_pixmap(width: u32, height: u32, samples: &[(f32, f32)], proj: Option<&Projection>) -> tiny_skia::Pixmap {
	let w = width as f32;
	let h = height as f32;
	let mut pixmap = tiny_skia::Pixmap::new(width, height).expect("バーンダウン用 Pixmap の確保に失敗しました");

	// 作画域。線やドットが端で欠けない程度の余白を上下左右に取る。
	let pad = (h * 0.16).max(1.5);
	let plot_l = pad;
	let plot_t = pad;
	let plot_w = (w - pad * 2.0).max(1.0);
	let plot_h = (h - pad * 2.0).max(1.0);
	let x = |t: f32| plot_l + t.clamp(0.0, 1.0) * plot_w;
	let y = |v: f32| plot_t + (1.0 - v.clamp(0.0, 100.0) / 100.0) * plot_h;

	// タスクバー/メニューバーの地色から切り離すための下地。角を丸めた矩形で全体を覆う。
	let radius = (h.min(w) * 0.2).max(0.0);
	if let Some(backdrop) = rounded_rect_path(0.5, 0.5, w - 1.0, h - 1.0, radius) {
		let mut paint = tiny_skia::Paint::default();
		paint.anti_alias = true;
		paint.set_color(icon_color(ICON_BACKDROP_COLOR));
		pixmap.fill_path(&backdrop, &paint, tiny_skia::FillRule::Winding, tiny_skia::Transform::identity(), None);
	}

	// 理想の対角線(0%→100%)。淡い基準線として先に敷く。
	let mut ib = tiny_skia::PathBuilder::new();
	ib.move_to(x(0.0), y(0.0));
	ib.line_to(x(1.0), y(100.0));
	if let Some(path) = ib.finish() {
		let mut paint = tiny_skia::Paint::default();
		paint.anti_alias = true;
		paint.set_color(icon_color(BURN_IDEAL_COLOR));
		let stroke = tiny_skia::Stroke { width: (h * 0.03).max(0.8), ..Default::default() };
		pixmap.stroke_path(&path, &paint, &stroke, tiny_skia::Transform::identity(), None);
	}

	// 実測点が無ければ背景と理想線だけで返す。
	let (f, used) = match samples.last() {
		Some(p) => *p,
		None => return pixmap,
	};

	// ペース色。既に使い切り・リセット前に枯渇見込みなら HIGH、理想より先行なら MID、余裕があれば LOW。
	let warn = proj.map(|p| p.warn).unwrap_or(false);
	let pace = if used >= 100.0 || warn {
		ICON_GAUGE_HIGH
	} else if used > 100.0 * f {
		ICON_GAUGE_MID
	} else {
		ICON_GAUGE_LOW
	};
	let line_w = (h * 0.05).max(1.0);

	// 使用%の塗り面と実測線。面は実測線の下(使用0%まで)をペース色の淡い塗りで埋める。
	if samples.len() >= 2 {
		let mut area = tiny_skia::PathBuilder::new();
		area.move_to(x(samples[0].0), y(0.0));
		for &(t, v) in samples {
			area.line_to(x(t), y(v));
		}
		area.line_to(x(f), y(0.0));
		area.close();
		if let Some(path) = area.finish() {
			let mut paint = tiny_skia::Paint::default();
			paint.anti_alias = true;
			paint.set_color(tiny_skia::Color::from_rgba8(pace[0], pace[1], pace[2], 70));
			pixmap.fill_path(&path, &paint, tiny_skia::FillRule::Winding, tiny_skia::Transform::identity(), None);
		}

		let mut ln = tiny_skia::PathBuilder::new();
		for (i, &(t, v)) in samples.iter().enumerate() {
			if i == 0 {
				ln.move_to(x(t), y(v));
			} else {
				ln.line_to(x(t), y(v));
			}
		}
		if let Some(path) = ln.finish() {
			let mut paint = tiny_skia::Paint::default();
			paint.anti_alias = true;
			paint.set_color(icon_color(pace));
			let stroke = tiny_skia::Stroke { width: line_w, line_cap: tiny_skia::LineCap::Round, line_join: tiny_skia::LineJoin::Round, ..Default::default() };
			pixmap.stroke_path(&path, &paint, &stroke, tiny_skia::Transform::identity(), None);
		}
	}

	// 線形投影。現在地から終点(枠を割るならその手前まで)をペース色の細線で伸ばす。実測線と見分けるため少し細く、わずかに透かす。
	if let Some(p) = proj {
		let mut pb = tiny_skia::PathBuilder::new();
		pb.move_to(x(f), y(used));
		pb.line_to(x(p.end.0), y(p.end.1));
		if let Some(path) = pb.finish() {
			let mut paint = tiny_skia::Paint::default();
			paint.anti_alias = true;
			paint.set_color(tiny_skia::Color::from_rgba8(pace[0], pace[1], pace[2], 210));
			let stroke = tiny_skia::Stroke { width: (line_w * 0.8).max(0.8), line_cap: tiny_skia::LineCap::Round, ..Default::default() };
			pixmap.stroke_path(&path, &paint, &stroke, tiny_skia::Transform::identity(), None);
		}
		// リセット前に枯渇する見込みなら、100%到達点を警戒色で打つ。現在地より先で、かつ枠内のときだけ。
		if p.warn {
			if let Some(hit) = p.hit_t {
				if hit > f && hit <= 1.0 {
					let mut cb = tiny_skia::PathBuilder::new();
					cb.push_circle(x(hit), y(100.0), (h * 0.09).max(1.5));
					if let Some(path) = cb.finish() {
						let mut paint = tiny_skia::Paint::default();
						paint.anti_alias = true;
						paint.set_color(icon_color(ICON_GAUGE_HIGH));
						pixmap.fill_path(&path, &paint, tiny_skia::FillRule::Winding, tiny_skia::Transform::identity(), None);
					}
				}
			}
		}
	}

	// 現在位置ドット。実測線の先端(現在地)へ明るい印を置く。
	let mut nb = tiny_skia::PathBuilder::new();
	nb.push_circle(x(f), y(used), (h * 0.09).max(1.5));
	if let Some(path) = nb.finish() {
		let mut paint = tiny_skia::Paint::default();
		paint.anti_alias = true;
		paint.set_color(icon_color(BURN_NOW_COLOR));
		pixmap.fill_path(&path, &paint, tiny_skia::FillRule::Winding, tiny_skia::Transform::identity(), None);
	}

	pixmap
}



// 対象枠の簡易バーンダウンを描き、トレイが前提とするストレートアルファの RGBA バイト列にして返す。draw_burndown_pixmap の描いた乗算済みアルファをストレートアルファへ戻す。
fn render_burndown_rgba(width: u32, height: u32, samples: &[(f32, f32)], proj: Option<&Projection>) -> Vec<u8> {
	demultiply_rgba(&draw_burndown_pixmap(width, height, samples, proj))
}










// フロントエンドの自前タイトルバー左上へ、トレイと同じ消費率ゲージを描いて返す。指定の辺長(px)で render_gauge_rgba を呼び、ストレートアルファの RGBA バイト列をそのまま渡す。webview 側は受け取った画素を canvas へ putImageData し、タスクバーやトレイと寸分違わぬ図柄をタイトルバーへ出す。表示倍率に合う実画素数は webview が決めるため、寸法は引数で受け取る。どの枠も値が無いときは空を返し、webview にゲージを隠させる。
#[cfg(windows)]
#[tauri::command]
fn gauge_icon_rgba(size: u32, session: Option<f32>, week: Option<f32>, week_fable: Option<f32>) -> Vec<u8> {
	if session.is_none() && week.is_none() && week_fable.is_none() {
		return Vec::new();
	}
	let size = size.clamp(1, 256);
	render_gauge_rgba(size, session, week, week_fable)
}










// macOS などウィンドウ左上にアイコンを置かない文化のプラットフォームでは、ゲージ画素を返さず空にする。webview 側は空を受け取るとタイトルバーのゲージを隠す。
#[cfg(not(windows))]
#[tauri::command]
fn gauge_icon_rgba(_size: u32, _session: Option<f32>, _week: Option<f32>, _week_fable: Option<f32>) -> Vec<u8> {
	Vec::new()
}










// トレイ(通知領域)の小アイコンの一辺の px を求める。通知領域が載るプライマリのタスクバー(Shell_TrayWnd)の DPI を起点に SM_CXSMICON を測り、その画面の拡大率ちょうどの寸法(100%→16, 125%→20, 150%→24, 200%→32 など)を得る。これにより描画側が等倍の1枚を渡せ、シェル側のスケーリングによるぼけを避けられる。タスクバーを掴めない場合は呼び出しスレッドの DPI 基準の値へ退く。
#[cfg(windows)]
fn tray_icon_px() -> u32 {
	use windows_sys::Win32::UI::HiDpi::{GetDpiForWindow, GetSystemMetricsForDpi};
	use windows_sys::Win32::UI::WindowsAndMessaging::{FindWindowW, GetSystemMetrics, SM_CXSMICON};

	let class: Vec<u16> = "Shell_TrayWnd\0".encode_utf16().collect();
	let size = unsafe {
		let taskbar = FindWindowW(class.as_ptr(), std::ptr::null());
		let dpi = if taskbar.is_null() { 0 } else { GetDpiForWindow(taskbar) };
		if dpi != 0 {
			GetSystemMetricsForDpi(SM_CXSMICON, dpi)
		} else {
			GetSystemMetrics(SM_CXSMICON)
		}
	};
	if size > 0 {
		size as u32
	} else {
		16
	}
}










// Windows 以外では DPI 連動のトレイ寸法取得を行わず、一般的な小アイコン寸法を返す。
#[cfg(not(windows))]
fn tray_icon_px() -> u32 {
	32
}










// タスクバーのボタンや Alt+Tab に出る大アイコン(ICON_BIG)の寸法を、タスクバーのモニタの DPI に合わせて求める。ウィンドウアイコンは大小2スロットへ同じ画像が入り、小アイコン(タイトルバー)はこれを縮小して使うため、大きい方の SM_CXICON へ合わせて焼けば双方が綺麗になる。タスクバーが見つからないときは標準の大アイコン寸法へ退避する。
#[cfg(windows)]
fn window_icon_px() -> u32 {
	use windows_sys::Win32::UI::HiDpi::{GetDpiForWindow, GetSystemMetricsForDpi};
	use windows_sys::Win32::UI::WindowsAndMessaging::{FindWindowW, GetSystemMetrics, SM_CXICON};

	let class: Vec<u16> = "Shell_TrayWnd\0".encode_utf16().collect();
	let size = unsafe {
		let taskbar = FindWindowW(class.as_ptr(), std::ptr::null());
		let dpi = if taskbar.is_null() { 0 } else { GetDpiForWindow(taskbar) };
		if dpi != 0 {
			GetSystemMetricsForDpi(SM_CXICON, dpi)
		} else {
			GetSystemMetrics(SM_CXICON)
		}
	};
	if size > 0 {
		size as u32
	} else {
		32
	}
}










// 直近に取得したメーター一式。設定変更など、新たな取得を伴わずにトレイアイコンを描き直すときの現在値の供給元にする。取得のたびに update_tray_icon が更新する。
static LAST_METERS: LazyLock<Mutex<BTreeMap<String, Meter>>> = LazyLock::new(|| Mutex::new(BTreeMap::new()));



// 新たな取得を伴わずにトレイを描き直すための現在値を返す。直近取得のメーターを優先し、無ければ履歴の最新サンプルへ退く。どちらも得られなければ None。
fn latest_usage(app: &tauri::AppHandle) -> Option<Usage> {
	let meters = LAST_METERS.lock().unwrap().clone();
	if !meters.is_empty() {
		return Some(Usage { meters, labels: BTreeMap::new(), raw: String::new() });
	}
	let history = read_history(app).ok()?;
	let last = history.iter().rev().find(|s| s.meters.values().any(|m| m.is_some()))?;
	let meters = last
		.meters
		.iter()
		.filter_map(|(k, m)| m.clone().map(|m| (k.clone(), m)))
		.collect();
	Some(Usage { meters, labels: BTreeMap::new(), raw: String::new() })
}



// トレイのバーンダウンアイコンの (幅, 高さ) を px で求める。Windows はトレイが正方形のため一辺を tray_icon_px に揃える。macOS などメニューバーの横幅が可変の環境では、高さをトレイ寸法に合わせつつ横へ広げ、時間軸を読み取りやすくする。
fn tray_burndown_px() -> (u32, u32) {
	let h = tray_icon_px();
	#[cfg(windows)]
	{
		(h, h)
	}
	#[cfg(not(windows))]
	{
		(((h as f32) * 1.8).round() as u32, h)
	}
}



// 設定の対象枠(session/week/week_fable)について、履歴と現在値から簡易バーンダウンを描いて (RGBA, 幅, 高さ) を返す。現在値・リセット時刻・窓の起点が揃わず描けないときは None を返し、呼び出し側でゲージへ退かせる。
fn try_render_tray_burndown(app: &tauri::AppHandle, usage: &Usage, target: &str) -> Option<(Vec<u8>, u32, u32)> {
	let (window_ms, key) = match target {
		"week" => (WEEK_WINDOW_MS, METER_WEEK_ALL),
		"week_fable" => (WEEK_WINDOW_MS, METER_WEEK_FABLE),
		_ => (SESSION_WINDOW_MS, METER_SESSION),
	};
	let cur = usage.meters.get(key);
	let used = cur.map(|m| m.used_pct as f32)?;

	let history = read_history(app).unwrap_or_default();
	// リセット時刻文字列。現在値のものを優先し、無ければ履歴の新しい方から探す。
	let reset_str = cur.and_then(|m| m.resets.clone()).or_else(|| {
		history.iter().rev().find_map(|s| {
			s.meters.get(key).and_then(|m| m.as_ref()).and_then(|x| x.resets.clone())
		})
	})?;

	let now = now_ms() as i64;
	let reset_ms = parse_reset_ms(&reset_str, now)?;
	let start_ms = reset_ms - window_ms;
	let span = window_ms as f32;

	// 窓内の実測点を (経過率, 使用%) へ移す。履歴は時刻順のため経過率も昇順に並ぶ。
	let mut samples: Vec<(f32, f32)> = history
		.iter()
		.filter_map(|s| {
			let m = s.meters.get(key)?.as_ref()?;
			let ts = s.ts as i64;
			if ts < start_ms || ts > reset_ms {
				return None;
			}
			Some(((ts - start_ms) as f32 / span, m.used_pct as f32))
		})
		.collect();

	// 現在値を最新点として末尾へ足し、履歴が古くても現在地を映す。経過率は窓内へ収める。
	let f_now = ((now - start_ms) as f32 / span).clamp(0.0, 1.0);
	samples.push((f_now, used));

	let proj = project_linear(&samples, f_now, used);
	let (w, h) = tray_burndown_px();
	Some((render_burndown_rgba(w, h, &samples, proj.as_ref()), w, h))
}



// 取得した利用枠をトレイアイコンへ反映する。設定 tray_style が "burndown-session"/"burndown-week"/"burndown-week-fable" なら対象枠の簡易バーンダウンを、"gauge"(または描けないとき)なら外周リング(週間)＋中央の円(5時間枠)のゲージを、現在の DPI に合う寸法で描いて差し替える。窓を隠していてもトレイは生きているため、隠したままでも最新の消費率をアイコンへ反映できる。値が揃わないときは既定アイコンのままにする。
fn update_tray_icon(app: &tauri::AppHandle, usage: &Usage) {
	// 設定変更時の描き直しに使えるよう、現在値を控えておく。
	*LAST_METERS.lock().unwrap() = usage.meters.clone();

	let settings = read_settings(app);
	// バーンダウン指定なら対象枠を取り出す。ゲージ指定や未知の値は None にしてゲージへ回す。
	let target = match settings.tray_style.as_str() {
		"burndown-session" => Some("session"),
		"burndown-week" => Some("week"),
		"burndown-week-fable" => Some("week_fable"),
		_ => None,
	};
	if let Some(target) = target {
		if let Some((rgba, w, h)) = try_render_tray_burndown(app, usage, target) {
			if let Some(tray) = app.tray_by_id(TRAY_ID) {
				let _ = tray.set_icon(Some(Image::new_owned(rgba, w, h)));
			}
			return;
		}
	}

	// ゲージ。バーンダウンを描けないときの退避も兼ねる。どの枠も無ければ既定アイコンのまま。
	let session = usage.meters.get(METER_SESSION).map(|m| m.used_pct as f32);
	let week = usage.meters.get(METER_WEEK_ALL).map(|m| m.used_pct as f32);
	let week_fable = usage.meters.get(METER_WEEK_FABLE).map(|m| m.used_pct as f32);
	if session.is_none() && week.is_none() && week_fable.is_none() {
		return;
	}
	let size = tray_icon_px();
	let rgba = render_gauge_rgba(size, session, week, week_fable);
	if let Some(tray) = app.tray_by_id(TRAY_ID) {
		let _ = tray.set_icon(Some(Image::new_owned(rgba, size, size)));
	}
}










// 取得した利用枠を、トレイと同じゲージ図柄でウィンドウアイコンへも反映する。タスクバーのボタンや Alt+Tab のアイコンが、焼き込んだ固定値ではなく現在の消費率を表すようにする。効くのは窓を表示している間に限る。どの枠も取得できないときは既定のウィンドウアイコンのままにする。
#[cfg(windows)]
fn update_window_icon(app: &tauri::AppHandle, usage: &Usage) {
	let session = usage.meters.get(METER_SESSION).map(|m| m.used_pct as f32);
	let week = usage.meters.get(METER_WEEK_ALL).map(|m| m.used_pct as f32);
	let week_fable = usage.meters.get(METER_WEEK_FABLE).map(|m| m.used_pct as f32);
	if session.is_none() && week.is_none() && week_fable.is_none() {
		return;
	}
	if let Some(window) = app.get_webview_window("main") {
		let size = window_icon_px();
		let rgba = render_gauge_rgba(size, session, week, week_fable);
		let _ = window.set_icon(Image::new_owned(rgba, size, size));
	}
}










// Windows 以外ではウィンドウアイコンの動的差し替えを行わない。タイトルバーやアイコンの扱いがプラットフォームで異なるため、対応は各プラットフォームの実装時に詰める。
#[cfg(not(windows))]
fn update_window_icon(_app: &tauri::AppHandle, _usage: &Usage) {}










// トレイメニューの図柄選択で使う CheckMenuItem 4種を保持する。メニューイベントと設定コマンドの双方から選択状態を書き換えられるよう、Tauri の管理状態として持ち回す。
struct TrayStyleItems {
	session: CheckMenuItem<tauri::Wry>,
	week: CheckMenuItem<tauri::Wry>,
	week_fable: CheckMenuItem<tauri::Wry>,
	gauge: CheckMenuItem<tauri::Wry>,
}




// 図柄選択の CheckMenuItem 4種のうち、指定の図柄に対応する1つだけへチェックを立てて単一選択を保つ。muda はラジオ項目を持たないため CheckMenuItem のチェックで代用する。管理状態が未登録(トレイ構成前)のときは何もしない。
fn sync_tray_style_checks(app: &tauri::AppHandle, style: &str) {
	if let Some(items) = app.try_state::<TrayStyleItems>() {
		let _ = items.session.set_checked(style == "burndown-session");
		let _ = items.week.set_checked(style == "burndown-week");
		let _ = items.week_fable.set_checked(style == "burndown-week-fable");
		let _ = items.gauge.set_checked(style == "gauge");
	}
}




// トレイメニューの図柄選択から呼ぶ。選んだ図柄を設定へ保存し、メニューのチェックを1つへ揃え、直近の値でトレイアイコンを描き直す。あわせてフロントへ変更を通知し、設定画面のピッカーの表示も追従させる。
fn select_tray_style(app: &tauri::AppHandle, style: &str) {
	let mut settings = read_settings(app);
	settings.tray_style = style.to_string();
	if let Err(e) = write_settings(app, &settings) {
		eprintln!("トレイ図柄の設定保存に失敗しました: {}", e);
	}
	sync_tray_style_checks(app, style);
	if let Some(usage) = latest_usage(app) {
		update_tray_icon(app, &usage);
	}
	let _ = app.emit("tray-style-changed", style.to_string());
}




// トレイアイコンとそのメニューを構成する。窓を閉じてもトレイへ常駐し計測を続けられるようにする。
fn setup_tray(app: &tauri::App) -> tauri::Result<()> {
	use tauri::menu::{PredefinedMenuItem, Submenu};

	// メニュー先頭にアプリ名とバージョンを見出しとして置く。文字列は tauri.conf.json 由来の PackageInfo から引くため、名称やバージョンを変えてもここは追従する。クリックしても何もしない見出しなので非活性にする。
	let pkg = app.package_info();
	let header = MenuItem::with_id(app, "app_header", format!("{} v{}", pkg.name, pkg.version), false, None::<&str>)?;
	let header_separator = PredefinedMenuItem::separator(app)?;
	let show = MenuItem::with_id(app, "show", "表示", true, None::<&str>)?;
	let settings = MenuItem::with_id(app, "settings", "設定", true, None::<&str>)?;

	// トレイアイコンに表示する図柄を切り替えるラジオ選択。muda はラジオ項目を持たないため CheckMenuItem を単一選択として扱い、選択のたびに他をチェック解除する。初期チェックは現在の設定に合わせる。ラベルは設定画面の図柄ピッカーの表記に揃える。
	let style = read_settings(app.handle()).tray_style;
	let style_session = CheckMenuItem::with_id(app, "tray_style:burndown-session", "セッション", true, style == "burndown-session", None::<&str>)?;
	let style_week = CheckMenuItem::with_id(app, "tray_style:burndown-week", "週間 (全モデル)", true, style == "burndown-week", None::<&str>)?;
	let style_week_fable = CheckMenuItem::with_id(app, "tray_style:burndown-week-fable", "週間 (Fable)", true, style == "burndown-week-fable", None::<&str>)?;
	let style_gauge = CheckMenuItem::with_id(app, "tray_style:gauge", "円グラフ", true, style == "gauge", None::<&str>)?;
	let style_menu = Submenu::with_items(app, "アイコン", true, &[&style_session, &style_week, &style_week_fable, &style_gauge])?;

	let quit = MenuItem::with_id(app, "quit", "終了", true, None::<&str>)?;
	let menu = Menu::with_items(app, &[&header, &header_separator, &show, &settings, &style_menu, &quit])?;

	// メニューイベントと設定コマンドの双方から図柄選択のチェックを更新できるよう、CheckMenuItem 4種を管理状態へ預ける。
	app.manage(TrayStyleItems { session: style_session, week: style_week, week_fable: style_week_fable, gauge: style_gauge });

	let mut builder = TrayIconBuilder::with_id(TRAY_ID)
		.tooltip("払底枯渇")
		.menu(&menu)
		.on_menu_event(|app, event| match event.id.as_ref() {
			"show" => show_main_window(app),
			"settings" => open_settings(app),
			// アイコンの図柄のラジオ選択。選んだ図柄を保存し、チェックを1つへ揃えてアイコンを描き直す。
			"tray_style:burndown-session" => select_tray_style(app, "burndown-session"),
			"tray_style:burndown-week" => select_tray_style(app, "burndown-week"),
			"tray_style:burndown-week-fable" => select_tray_style(app, "burndown-week-fable"),
			"tray_style:gauge" => select_tray_style(app, "gauge"),
			// 終了前に現在のウィンドウ配置を保存する。トレイから直接終了する場合は CloseRequested を経ないため、ここで保存しないと最後の移動・リサイズが残らない。
			"quit" => {
				romly_tauri_common::window_state::save(app);
				app.exit(0);
			}
			_ => {}
		});

	// Windows は通知領域アイコンの左クリックでメインウィンドウを表示し、メニューは右クリックで出す慣例。左クリックでメニューを開かせないよう抑止したうえで、左ボタンの離しでウィンドウを表示する。
	#[cfg(not(target_os = "macos"))]
	{
		builder = builder
			.show_menu_on_left_click(false)
			.on_tray_icon_event(|tray, event| {
				if let TrayIconEvent::Click {
					button: MouseButton::Left,
					button_state: MouseButtonState::Up,
					..
				} = event
				{
					show_main_window(tray.app_handle());
				}
			});
	}

	// macOS はステータスバーアイコンの左クリックでメニューを出すのが慣例で、アイコン単体ではウィンドウを開かない。左クリックでメニューを表示させ、クリックでウィンドウを開く処理は付けない。
	#[cfg(target_os = "macos")]
	{
		builder = builder.show_menu_on_left_click(true);
	}

	if let Some(icon) = app.default_window_icon() {
		builder = builder.icon(icon.clone());
	}

	let tray = builder.build(app)?;

	// macOS のステータスバーアイコンは右クリックに反応させない慣例に合わせ、右クリックでのメニュー表示を切る。tray-icon の既定は左右どちらのクリックでもメニューを出すが、Tauri のビルダーは左クリック側しか公開していないため、内部の tray-icon を直接操作して右クリック表示だけを無効化する。
	#[cfg(target_os = "macos")]
	{
		let _ = tray.with_inner_tray_icon(|inner| {
			inner.set_show_menu_on_right_click(false);
		});
	}

	#[cfg(not(target_os = "macos"))]
	let _ = tray;

	Ok(())
}




// macOS のアプリ名メニューを、既定メニュー(File/Edit/View/Window/Help 一式)の代わりに最小構成へ差し替える。テキスト入力も選択も持たないアプリのため Edit 等の既定項目は不要で、設定・更新・終了だけを残す。トレイの on_menu_event と同じグローバルのメニューイベント列へ流れる都合上、id はトレイ(show/settings/quit)と重ならないよう app_ 接頭辞で分ける。重なると同一イベントで双方のハンドラが発火して二重動作になる。Windows はカスタムタイトルバーでメニューバーを持たないため、この差し替えは macOS のみ行う。
#[cfg(target_os = "macos")]
fn setup_app_menu(app: &tauri::App) -> tauri::Result<()> {
	use tauri::menu::{PredefinedMenuItem, Submenu};

	let settings = MenuItem::with_id(app, "app_settings", "設定…", true, Some("Cmd+Comma"))?;
	let update = MenuItem::with_id(app, "app_update", "更新", true, Some("Cmd+R"))?;
	let separator = PredefinedMenuItem::separator(app)?;
	let quit = MenuItem::with_id(app, "app_quit", "終了", true, Some("Cmd+Q"))?;
	// 先頭の Submenu が macOS のアプリ名メニューになる。表示名は OS がプロセス名へ差し替えるため、ここで与える文字列は表に出ない。
	let app_menu = Submenu::with_items(app, "払底枯渇", true, &[&settings, &update, &separator, &quit])?;
	let menu = Menu::with_items(app, &[&app_menu])?;
	app.set_menu(menu)?;

	app.on_menu_event(|app, event| match event.id.as_ref() {
		"app_settings" => open_settings(app),
		"app_update" => trigger_refresh(app),
		// トレイの終了と同じく、終了前に現在のウィンドウ配置を保存してから抜ける。
		"app_quit" => {
			romly_tauri_common::window_state::save(app);
			app.exit(0);
		}
		_ => {}
	});

	Ok(())
}










#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
	let mut builder = tauri::Builder::default();

	// 二重起動を防ぎ、二個目の起動は一個目のウィンドウ復帰に変える。複数プロセスが同じ history.jsonl を同時に書いて奪い合うのを避けるため。二個目の起動を検知する都合上、単一インスタンスは他のプラグインより先に登録する。
	#[cfg(desktop)]
	{
		builder = builder.plugin(tauri_plugin_single_instance::init(|app, _argv, _cwd| {
			show_main_window(app);
		}));
		// ログイン時の自動起動を登録・解除できるようにする。登録する起動コマンドへ --autostart を付け、自動起動からの起動を launched_at_startup で見分けてトレイのみで常駐させる。第1引数は macOS でのみ意味を持ち、Windows では無視される。
		builder = builder.plugin(tauri_plugin_autostart::init(
			tauri_plugin_autostart::MacosLauncher::LaunchAgent,
			Some(vec!["--autostart"]),
		));
	}

	builder
		// ウィンドウの位置・サイズ・最大化状態を次回起動へ引き継ぐ。移動・リサイズの捕捉と終了時の書き出しをプラグインが担い、前回の配置の復元は setup で行う。トレイへ畳むときのように終了を経ない契機では window_state::save を明示的に呼ぶ。
		.plugin(romly_tauri_common::window_state::plugin())
		.setup(|app| {
			setup_tray(app)?;
			// macOS では既定メニューを最小構成(設定・更新・終了)へ差し替える。Windows はメニューバーを持たないため何もしない。
			#[cfg(target_os = "macos")]
			setup_app_menu(app)?;
			// 保存済みのテーマ設定を起動直後のウィンドウへ適用し、初期表示から選択中の配色にする。
			let settings = read_settings(app.handle());
			apply_theme(app.handle(), &settings);
			// フォーカス喪失時に隠す設定を、ウィンドウイベントハンドラが参照するランタイムのフラグへ写す。
			HIDE_ON_BLUR.store(settings.hide_on_blur, Ordering::Relaxed);
			// 半透明のシステム背景(Mica 等)を当てて地をネイティブにする。Mica はウィンドウのテーマに追従するため、テーマ適用の後に当てて初期の明暗を揃える。
			romly_tauri_common::apply_backdrop(app.handle());
			// 前回のウィンドウ位置・サイズを、現在のモニター構成へ合わせて補正してから復元する。表示の前に整えることで、初期表示で位置やサイズが飛ぶのを避ける。
			romly_tauri_common::window_state::restore(app.handle());
			start_poller(app.handle().clone());
			// 手動起動ならウィンドウを表示し、自動起動ならトレイのみで常駐する。ウィンドウは visible:false で生成されるため、表示する場合だけここで前面に出す。テーマ適用の後に表示することで、初期表示で配色がちらつくのを避ける。
			if !launched_at_startup() {
				show_main_window(app.handle());
			}
			Ok(())
		})
		.on_window_event(|window, event| match event {
			// 窓を閉じる操作ではプロセスを終了させず、現在の配置を保存してからトレイへ隠して計測を継続する。
			tauri::WindowEvent::CloseRequested { api, .. } => {
				api.prevent_close();
				hide_to_tray(window);
			}
			// フォーカスを失った時に自動でトレイへ隠す設定が有効なら、閉じる操作と同じく配置を保存してから隠し、計測を継続する。
			// ただし枠なしウィンドウの縁を掴んでリサイズを始めると、窓は前面のままなのに一過性のフォーカス喪失イベントが飛ぶ。
			// それで畳むとリサイズできないため、BLUR_HIDE_GRACE だけ待ってから改めてフォーカス状態を見て、本当に前面を失ったままの時だけ畳む。
			// リサイズ中は自分が前面(is_focused が true)なので畳まれず、他アプリへ切り替えた本物の喪失だけが畳まれる。
			// 表示中で最小化していない時だけ隠し、既に隠れている時やトレイへ畳んだ直後の余分な発火では何もしない。
			// Windows の共有 UI を開いている間(SHARE_UI_OPEN が真の間)は、隠すと共有 UI まで閉じてしまうため畳まない。
			tauri::WindowEvent::Focused(false) if HIDE_ON_BLUR.load(Ordering::Relaxed) => {
				let window = window.clone();
				std::thread::spawn(move || {
					std::thread::sleep(BLUR_HIDE_GRACE);
					let app = window.app_handle().clone();
					let _ = app.run_on_main_thread(move || {
						if HIDE_ON_BLUR.load(Ordering::Relaxed)
							&& !SHARE_UI_OPEN.load(Ordering::Relaxed)
							&& !window.is_focused().unwrap_or(false)
							&& window.is_visible().unwrap_or(false)
							&& !window.is_minimized().unwrap_or(false)
						{
							hide_to_tray(&window);
						}
					});
				});
			}
			// 共有の終了・取り消しの通知が届かない終わり方をしても、隠さない扱いが残り続けないよう、ウィンドウがフォーカスを取り戻した時にも SHARE_UI_OPEN を落とす。
			tauri::WindowEvent::Focused(true) => {
				SHARE_UI_OPEN.store(false, Ordering::Relaxed);
			}
			_ => {}
		})
		.invoke_handler(tauri::generate_handler![
			get_usage,
			get_history,
			open_error_log,
			set_tray_tooltip,
			get_settings,
			set_settings,
			get_autostart,
			set_autostart,
			quit_app,
			app_version,
			save_image,
			copy_image,
			open_share_page,
			share_image,
			gauge_icon_rgba,
			romly_tauri_common::accent_color,
			romly_tauri_common::win_minimize,
			romly_tauri_common::win_toggle_maximize,
			romly_tauri_common::win_is_maximized,
			romly_tauri_common::win_start_drag,
			romly_tauri_common::win_close
		])
		.run(tauri::generate_context!())
		.expect("error while running tauri application");
}










#[cfg(test)]
mod tests {
	use super::*;

	// /usage の実出力に倣ったサンプル。メーター群の後に続く分析ブロック(%を含むがメーターではない行)も含め、誤検出しないことを検証する。
	const SAMPLE: &str = "You are currently using your subscription to power your Claude Code usage\n\nCurrent session: 82% used · resets Jul 18, 1:29pm (Asia/Tokyo)\nCurrent week (all models): 46% used · resets Jul 18, 6:59pm (Asia/Tokyo)\nCurrent week (Fable): 87% used · resets Jul 18, 6:59pm (Asia/Tokyo)\n\nWhat's contributing to your limits usage?\nApproximate, based on local sessions on this machine — does not include other devices or claude.ai.\n\nLast 24h · 659 requests · 23 sessions\n  34% of your usage was at >150k context\n  Top skills: /commit 16%, /winui:winui-packaging 2%\n";

	#[test]
	fn parses_meters_from_current_response() {
		let u = parse_usage(SAMPLE);

		// 分析ブロックの行がメーターとして混入しないこと。
		assert_eq!(u.meters.len(), 3);

		let s = u.meters.get("session").expect("session メーターが取れること");
		assert_eq!(s.used_pct, 82);
		assert_eq!(s.resets.as_deref(), Some("Jul 18, 1:29pm (Asia/Tokyo)"));

		let w = u.meters.get("week_all").expect("week_all メーターが取れること");
		assert_eq!(w.used_pct, 46);
		assert_eq!(w.resets.as_deref(), Some("Jul 18, 6:59pm (Asia/Tokyo)"));

		let f = u.meters.get("week_fable").expect("week_fable メーターが取れること");
		assert_eq!(f.used_pct, 87);
		assert_eq!(f.resets.as_deref(), Some("Jul 18, 6:59pm (Asia/Tokyo)"));

		// 未知の枠を表示するときの名前として、応答上のラベルが控えられること。
		assert_eq!(u.labels.get("week_fable").map(String::as_str), Some("week (Fable)"));
	}




	// resets を伴わないメーター行と、分の無いリセット表記(7pm)を読めること。"Sonnet only" のラベルが従来の履歴と同じ week_sonnet キーへ落ち、キーの連続性が保たれることも確認する。
	#[test]
	fn parses_meters_without_resets() {
		let u = parse_usage("Current session: 33% used · resets Jun 23, 4:10am (Asia/Tokyo)\nCurrent week (all models): 50% used · resets Jun 27, 7pm (Asia/Tokyo)\nCurrent week (Sonnet only): 0% used\n");
		assert_eq!(u.meters.get("week_all").unwrap().resets.as_deref(), Some("Jun 27, 7pm (Asia/Tokyo)"));
		let ws = u.meters.get("week_sonnet").expect("week_sonnet メーターが取れること");
		assert_eq!(ws.used_pct, 0);
		assert_eq!(ws.resets, None);
	}




	// "% used" と resets の間に経過を表す項目("56m of 5h"・"day 5 of 7")が入った行から、消費%とリセット時刻を読み取れること。経過の項目だけで resets の無い行も読み取れること。
	#[test]
	fn parses_meters_with_extra_segments() {
		let text = "Current session: 16% used · 56m of 5h · resets Dec 16, 11:40pm (Asia/Tokyo)\nCurrent week (all models): 39% used · day 5 of 7 · resets Dec 19, 7pm (Asia/Tokyo)\nCurrent week (Fable): 57% used · resets Dec 19, 7pm (Asia/Tokyo)\nCurrent month: 5% used · day 3 of 30\n";
		let u = parse_usage(text);
		assert_eq!(u.meters.len(), 4);

		let s = u.meters.get("session").expect("session メーターが取れること");
		assert_eq!(s.used_pct, 16);
		assert_eq!(s.resets.as_deref(), Some("Dec 16, 11:40pm (Asia/Tokyo)"));

		let w = u.meters.get("week_all").expect("week_all メーターが取れること");
		assert_eq!(w.used_pct, 39);
		assert_eq!(w.resets.as_deref(), Some("Dec 19, 7pm (Asia/Tokyo)"));

		let m = u.meters.get("month").expect("month メーターが取れること");
		assert_eq!(m.used_pct, 5);
		assert_eq!(m.resets, None);

		assert!(unparsed_meter_lines(text).is_empty());
	}




	// メーター行の書き出しを持つのに読み取れない行だけが、読み取れなかった行として返ること。メーター行でない行は対象にならない。
	#[test]
	fn reports_unparsed_meter_lines() {
		let lines = unparsed_meter_lines("You are currently using your subscription\nCurrent session: 16% used\n  Current week (all models): 39 percent used\nLast 24h · 929 requests\n");
		assert_eq!(lines, vec!["Current week (all models): 39 percent used".to_string()]);
	}




	// ラベルからのキー導出。主部と括弧内修飾の正規化と、修飾なし・未知ラベルの扱いを確認する。
	#[test]
	fn derives_meter_keys() {
		assert_eq!(meter_key("session"), "session");
		assert_eq!(meter_key("week (all models)"), "week_all");
		assert_eq!(meter_key("week (Sonnet only)"), "week_sonnet");
		assert_eq!(meter_key("week (Fable)"), "week_fable");
		assert_eq!(meter_key("week (Opus 4.8)"), "week_opus");
		assert_eq!(meter_key("month"), "month");
		assert_eq!(meter_key(""), "");
	}










	// 利用枠以外のテキスト(/usage が地の文を返した場合など)ではメーターが空になることを確認する。fetch_usage はこの状態を原因付きのエラーへ変える。
	#[test]
	fn unparseable_text_yields_no_meters() {
		let u = parse_usage("これは利用枠の出力ではない任意のテキスト。");
		assert!(u.meters.is_empty());
	}










	#[test]
	fn excerpt_collapses_whitespace_and_truncates() {
		assert_eq!(excerpt("  a\n\nb\tc  "), "a b c");
		let long: String = std::iter::repeat('あ').take(250).collect();
		let e = excerpt(&long);
		// 200文字に切り詰め、末尾へ省略記号を1つ付ける。
		assert_eq!(e.chars().count(), 201);
		assert!(e.ends_with('…'));
	}




	// リセット文字列の壁時計成分を、カンマ区切り・" at " 区切り・分なし・12時制の境目・年付きまで取り出せること。
	#[test]
	fn parses_reset_components() {
		assert_eq!(parse_reset_components("Jun 23, 4:10am (Asia/Tokyo)"), Some((None, 6, 23, 4, 10)));
		assert_eq!(parse_reset_components("Jul 2 at 5:29am (Asia/Tokyo)"), Some((None, 7, 2, 5, 29)));
		// 分なしの午後表記。7pm は19時。
		assert_eq!(parse_reset_components("Jun 27, 7pm (Asia/Tokyo)"), Some((None, 6, 27, 19, 0)));
		// 12am は0時、12pm は12時。
		assert_eq!(parse_reset_components("Dec 31, 12:00am"), Some((None, 12, 31, 0, 0)));
		assert_eq!(parse_reset_components("Jan 1, 12:30pm"), Some((None, 1, 1, 12, 30)));
		// 日の後ろに年が付く表記。
		assert_eq!(parse_reset_components("Jan 2, 2027, 7pm (Asia/Tokyo)"), Some((Some(2027), 1, 2, 19, 0)));
		assert_eq!(parse_reset_components("Jan 2, 2027 at 7:05pm (Asia/Tokyo)"), Some((Some(2027), 1, 2, 19, 5)));
		// 利用枠以外の文字列は成分を持たない。
		assert_eq!(parse_reset_components("no reset here"), None);
	}




	// 中央値は奇数個で中央、偶数個で中央2点の平均。空なら None。
	#[test]
	fn median_odd_even_empty() {
		assert_eq!(median(&[]), None);
		assert_eq!(median(&[3.0]), Some(3.0));
		assert_eq!(median(&[1.0, 3.0]), Some(2.0));
		assert_eq!(median(&[1.0, 2.0, 9.0]), Some(2.0));
	}




	// 一定ペースで先行し残容量を早く食う系列では、リセット前の枯渇(warn)と到達経過率を投影できること。
	#[test]
	fn projects_early_depletion() {
		let samples = [(0.0, 0.0), (0.25, 40.0), (0.5, 80.0)];
		let p = project_linear(&samples, 0.5, 80.0).expect("投影が立つこと");
		assert!(p.warn);
		// 率160(%/経過率)で残20%を食うと 0.5 + 20/160 = 0.625 で100%到達。
		assert!((p.hit_t.unwrap() - 0.625).abs() < 1e-3);
	}




	// 余裕のある系列ではリセットまで枠を割らず(warn=false)、投影線の終点がリセット時点の投影使用%になること。
	#[test]
	fn projects_comfortable() {
		let samples = [(0.0, 0.0), (0.25, 10.0), (0.5, 20.0)];
		let p = project_linear(&samples, 0.5, 20.0).expect("投影が立つこと");
		assert!(!p.warn);
		// 枠を割らないため end は経過率1.0(リセット時点)まで伸び、その使用%が投影使用%。
		assert!((p.end.0 - 1.0).abs() < 1e-6);
		assert!((p.end.1 - 40.0).abs() < 1e-3);
	}




	// 実測点の張る範囲が狭い序盤は投影を控えて None を返すこと。
	#[test]
	fn projection_withheld_when_span_too_small() {
		let samples = [(0.48, 79.0), (0.5, 80.0)];
		assert!(project_linear(&samples, 0.5, 80.0).is_none());
	}










	#[test]
	fn history_roundtrip() {
		let path = std::env::temp_dir().join("cusspike_test_history.jsonl");
		let _ = std::fs::remove_file(&path);

		let s1 = Sample {
			ts: 1000,
			meters: BTreeMap::from([
				(
					"session".to_string(),
					Some(Meter {
						used_pct: 33,
						resets: Some("Jun 23, 4:10am".to_string()),
					}),
				),
				(
					"week_fable".to_string(),
					Some(Meter {
						used_pct: 87,
						resets: Some("Jul 18, 6:59pm".to_string()),
					}),
				),
			]),
		};
		let s2 = Sample { ts: 2000, meters: BTreeMap::new() };

		append_sample_to(&path, &s1).unwrap();
		append_sample_to(&path, &s2).unwrap();

		let got = read_history_from(&path).unwrap();
		assert_eq!(got.len(), 2);
		assert_eq!(got[0].ts, 1000);
		assert_eq!(got[0].meters.get("session").unwrap().as_ref().unwrap().used_pct, 33);
		assert_eq!(got[0].meters.get("week_fable").unwrap().as_ref().unwrap().used_pct, 87);
		assert_eq!(got[1].ts, 2000);
		assert!(got[1].meters.is_empty());

		let _ = std::fs::remove_file(&path);
	}




	// 既存の履歴ファイルにある固定3枠形式の行(null の枠を含む)が、そのままサンプルとして読めることを確認する。
	#[test]
	fn reads_fixed_key_history_line() {
		let line = r#"{"ts":1000,"session":{"used_pct":33,"resets":"Jun 23, 4:10am"},"week_all":null,"week_sonnet":{"used_pct":0,"resets":null}}"#;
		let s: Sample = serde_json::from_str(line).unwrap();
		assert_eq!(s.ts, 1000);
		assert_eq!(s.meters.get("session").unwrap().as_ref().unwrap().used_pct, 33);
		assert!(s.meters.get("week_all").unwrap().is_none());
		let ws = s.meters.get("week_sonnet").unwrap().as_ref().unwrap();
		assert_eq!(ws.used_pct, 0);
		assert_eq!(ws.resets, None);
	}




	// CF_DIBV5 のバイト列が、BITMAPV5HEADER(124B)に続けて、下の行から順に B,G,R,A の並びで画素を持つこと。
	#[cfg(windows)]
	#[test]
	fn dibv5_puts_rows_bottom_up_in_bgra() {
		let mut pixmap = tiny_skia::Pixmap::new(2, 2).unwrap();
		// 上の行の左端を赤、下の行の左端を緑にする。不透明なので乗算済みとストレートアルファの値は一致する。
		pixmap.pixels_mut()[0] = tiny_skia::ColorU8::from_rgba(255, 0, 0, 255).premultiply();
		pixmap.pixels_mut()[2] = tiny_skia::ColorU8::from_rgba(0, 255, 0, 255).premultiply();

		let dib = dibv5_from_pixmap(&pixmap);
		assert_eq!(dib.len(), 124 + 2 * 2 * 4);
		// 画素列の先頭は下の行の左端(緑)。
		assert_eq!(&dib[124..128], &[0, 255, 0, 255]);
		// 3番目の画素は上の行の左端(赤)。
		assert_eq!(&dib[132..136], &[0, 0, 255, 255]);
	}




	// 投稿画面の URL へ、本文が空白を %20、# を %23 としてパーセントエンコードされて入ること。
	#[test]
	fn builds_share_page_urls() {
		assert_eq!(
			share_page_url("x", None, "セッション 42% #払底枯渇").unwrap(),
			"https://x.com/intent/tweet?text=%E3%82%BB%E3%83%83%E3%82%B7%E3%83%A7%E3%83%B3%2042%25%20%23%E6%89%95%E5%BA%95%E6%9E%AF%E6%B8%87"
		);
		assert_eq!(
			share_page_url("threads", None, "a b").unwrap(),
			"https://www.threads.com/intent/post?text=a%20b"
		);
		assert_eq!(
			share_page_url("misskey", Some("misskey.io"), "a").unwrap(),
			"https://misskey.io/share?text=a"
		);
		// サーバーの要る共有先でサーバーが空なら、未知の共有先と同じくエラーにする。
		assert!(share_page_url("misskey", Some(""), "a").is_err());
		assert!(share_page_url("unknown", None, "a").is_err());
	}




	// サーバーの指定から、ホスト名とポートだけを取り出すこと。
	#[test]
	fn extracts_share_hosts() {
		assert_eq!(share_host("misskey.io").unwrap(), "misskey.io");
		assert_eq!(share_host("  https://misskey.io/  ").unwrap(), "misskey.io");
		assert_eq!(
			share_host("https://misskey.io/@user").unwrap(),
			"misskey.io"
		);
		assert_eq!(share_host("example.com:8443").unwrap(), "example.com:8443");
		assert!(share_host("").is_err());
		assert!(share_host("   ").is_err());
	}




	// 共有メニューの位置を "x,y,幅,高さ" から読み、解釈できない成分は 0 とみなすこと。
	#[test]
	fn parses_share_anchor() {
		assert_eq!(parse_anchor("10,20.5,30,40"), [10.0, 20.5, 30.0, 40.0]);
		assert_eq!(parse_anchor("10,abc"), [10.0, 0.0, 0.0, 0.0]);
		assert_eq!(parse_anchor(""), [0.0; 4]);
	}
}
