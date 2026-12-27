//! Windows 用: systemd の代わりに、parqlog run をこのアプリの子プロセスとして起動・停止する。
//!
//! - 起動: `parqlog --config <設定> run --stop-on-stdin-eof`（コンソール窓は出さない）
//! - 停止: 標準入力を閉じる → parqlog はバッファを書き切ってから終了する（応答が無ければ強制終了）
//! - ログ: 設定ファイルと同じフォルダの parqlog.log（前回分は parqlog.log.1）
//! - このアプリを終了すると、このアプリが起動した parqlog も停止する

use crate::service::ServiceInfo;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, ExitStatus, Stdio};
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

struct Proc {
    child: Child,
    /// これを閉じると parqlog が停止する
    stdin: Option<ChildStdin>,
    exited: Option<ExitStatus>,
}

static PROC: Mutex<Option<Proc>> = Mutex::new(None);

fn lock() -> MutexGuard<'static, Option<Proc>> {
    PROC.lock().unwrap_or_else(|e| e.into_inner())
}

/// 設定ファイル・データ・ログを置くフォルダ（Windows）
///
/// 1. 環境変数 PARQLOG_HOME
/// 2. カレントフォルダに parqlog.toml があればそこ（従来の `parqlog run` と同じ場所）
/// 3. %LOCALAPPDATA%\parqlog
pub fn home_dir() -> PathBuf {
    static HOME: OnceLock<PathBuf> = OnceLock::new();
    HOME.get_or_init(|| {
        if let Some(h) = std::env::var_os("PARQLOG_HOME") {
            return PathBuf::from(h);
        }
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        if cwd.join("parqlog.toml").is_file() {
            return cwd;
        }
        match std::env::var_os("LOCALAPPDATA") {
            Some(d) => PathBuf::from(d).join("parqlog"),
            None => cwd,
        }
    })
    .clone()
}

fn work_dir(cfg: &Path) -> PathBuf {
    cfg.parent().filter(|d| !d.as_os_str().is_empty()).map(Path::to_path_buf).unwrap_or_else(home_dir)
}

pub fn log_path() -> PathBuf {
    work_dir(&crate::config_path()).join("parqlog.log")
}

/// parqlog.exe を探す
///
/// 1. 環境変数 PARQLOG_EXE
/// 2. このアプリと同じフォルダ
/// 3. 上位フォルダの target\release / target\debug（開発中: リポジトリで cargo build した物）
/// 4. PATH
pub fn find_exe() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("PARQLOG_EXE") {
        let p = PathBuf::from(p);
        return p.is_file().then_some(p);
    }
    let name = format!("parqlog{}", std::env::consts::EXE_SUFFIX);
    let me = std::env::current_exe().ok().and_then(|p| p.canonicalize().ok());
    let mut cands = vec![];
    if let Some(me) = &me {
        if let Some(dir) = me.parent() {
            cands.push(dir.join(&name));
        }
        for a in me.ancestors().skip(1) {
            for profile in ["release", "debug"] {
                cands.push(a.join("target").join(profile).join(&name));
            }
        }
    }
    if let Some(path) = std::env::var_os("PATH") {
        cands.extend(std::env::split_paths(&path).map(|d| d.join(&name)));
    }
    // インストール後はこのアプリ自身も parqlog.exe という名前になり得るので除く
    let is_me = |p: &Path| me.is_some() && p.canonicalize().ok() == me;
    cands.into_iter().find(|p| p.is_file() && !is_me(p))
}

fn hide_window(cmd: &mut Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(not(windows))]
    let _ = cmd;
}

/// 子プロセスが終わっていれば記録する。動いていれば true
fn alive(p: &mut Proc) -> bool {
    if p.exited.is_none() {
        if let Ok(Some(st)) = p.child.try_wait() {
            p.exited = Some(st);
            p.stdin = None;
        }
    }
    p.exited.is_none()
}

pub fn status() -> ServiceInfo {
    let installed = find_exe().is_some();
    let mut g = lock();
    if let Some(p) = g.as_mut() {
        if alive(p) {
            return ServiceInfo { installed: true, state: "running".into(), pid: Some(p.child.id()), manager: "process".into() };
        }
        if p.exited.is_some_and(|st| !st.success()) && !crate::api_alive() {
            return ServiceInfo { installed, state: "failed".into(), pid: None, manager: "process".into() };
        }
    }
    drop(g);
    // 自分で起動していなくても、コンソールで parqlog run が動いていれば稼働中とみなす
    let state = if crate::api_alive() { "running" } else { "stopped" };
    ServiceInfo { installed: installed || state == "running", state: state.into(), pid: None, manager: "process".into() }
}

pub fn start() -> Result<(), String> {
    let mut g = lock();
    if let Some(p) = g.as_mut() {
        if alive(p) {
            return Err("既に起動しています".into());
        }
    }
    if crate::api_alive() {
        return Err("既に別の parqlog が動いています".into());
    }
    let exe = find_exe().ok_or("parqlog.exe が見つかりません（cargo build -p parqlog でビルドするか、環境変数 PARQLOG_EXE で場所を指定してください）")?;
    let cfg = crate::config_path();
    let dir = work_dir(&cfg);
    std::fs::create_dir_all(&dir).map_err(|e| format!("フォルダを作れません: {}: {e}", dir.display()))?;

    // 設定ファイルが無ければ既定値で作る（設定画面で編集できるように）
    if !cfg.exists() {
        let mut c = Command::new(&exe);
        c.arg("--config").arg(&cfg).arg("init-config").current_dir(&dir).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
        hide_window(&mut c);
        let _ = c.status();
    }

    let log = dir.join("parqlog.log");
    let _ = std::fs::rename(&log, dir.join("parqlog.log.1"));
    let out = File::create(&log).map_err(|e| format!("ログファイルを作れません: {}: {e}", log.display()))?;
    let err = out.try_clone().map_err(|e| e.to_string())?;

    let mut c = Command::new(&exe);
    c.arg("--config")
        .arg(&cfg)
        .arg("run")
        .arg("--stop-on-stdin-eof")
        .current_dir(&dir)
        .stdin(Stdio::piped())
        .stdout(out)
        .stderr(err);
    hide_window(&mut c);
    let mut child = c.spawn().map_err(|e| format!("{} を起動できません: {e}", exe.display()))?;
    let stdin = child.stdin.take();
    let mut p = Proc { child, stdin, exited: None };

    // 設定の誤りなどですぐ終わっていないか確認する
    std::thread::sleep(Duration::from_millis(800));
    if !alive(&mut p) {
        let st = p.exited.map(|s| s.to_string()).unwrap_or_default();
        let tail = log_tail(5).unwrap_or_default();
        *g = Some(p);
        return Err(format!("parqlog がすぐに終了しました（{st}）\n{}", tail.trim()));
    }
    *g = Some(p);
    Ok(())
}

/// このアプリが起動した parqlog を止める
pub fn stop() -> Result<(), String> {
    let taken = {
        let mut g = lock();
        if g.as_mut().is_some_and(alive) {
            g.take()
        } else {
            None
        }
    };
    let Some(mut p) = taken else {
        if crate::api_alive() {
            return Err("このアプリが起動した parqlog ではないため停止できません（実行しているコンソールで Ctrl+C を押してください）".into());
        }
        return Ok(());
    };
    // 標準入力を閉じると、parqlog はバッファを書き切ってから終了する
    drop(p.stdin.take());
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        match p.child.try_wait() {
            Ok(Some(_)) => return Ok(()),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(200)),
            _ => break,
        }
    }
    let _ = p.child.kill();
    let _ = p.child.wait();
    Err("30 秒待っても終了しなかったため強制終了しました".into())
}

pub fn restart() -> Result<(), String> {
    stop()?;
    start()
}

/// アプリ終了時: このアプリが起動した parqlog があれば止める
pub fn shutdown() {
    let owned = lock().as_mut().is_some_and(alive);
    if owned {
        let _ = stop();
    }
}

/// parqlog.log の末尾
pub fn log_tail(lines: usize) -> Result<String, String> {
    let path = log_path();
    let mut f = match File::open(&path) {
        Ok(f) => f,
        Err(_) => return Ok(format!("（ログがありません: {}）", path.display())),
    };
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    let want = (lines as u64 * 400).max(64 * 1024);
    let start = len.saturating_sub(want);
    f.seek(SeekFrom::Start(start)).map_err(|e| e.to_string())?;
    let mut buf = vec![];
    f.read_to_end(&mut buf).map_err(|e| e.to_string())?;
    let text = String::from_utf8_lossy(&buf);
    let all: Vec<&str> = text.lines().skip(if start > 0 { 1 } else { 0 }).collect();
    let from = all.len().saturating_sub(lines);
    Ok(all[from..].join("\n"))
}
