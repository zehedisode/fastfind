//! Kalıcı yerel MCP daemon'u: aynı proje için açılan yeni oturumlar, dil
//! sunucusunu ve sembol hafızasını yeniden başlatmak yerine çalışan daemon'a
//! bağlanır. MCP stdio istemcisine karşı davranış değişmez.

use anyhow::{Context, Result, bail};
use std::fs::{self, DirBuilder};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::ErrorKind;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant, UNIX_EPOCH};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, BufWriter};
use tokio::net::{UnixListener, UnixStream};

use crate::engine::Engine;
use crate::fsutil::env_compat;
use crate::mcp;

const DEFAULT_IDLE_SECS: u64 = 900;
const DEFAULT_LSP_IDLE_SECS: u64 = 10;
const DAEMON_ENV_KEYS: &[&str] = &[
    "FASTFIND_HOME",
    "GLYPH_HOME",
    "SERENA_HOME",
    "FASTFIND_LSP_IDLE_SECS",
    "GLYPH_LSP_IDLE_SECS",
    "FASTFIND_CACHE_DIR",
    "GLYPH_CACHE_DIR",
    "FASTFIND_NO_WARMUP",
    "GLYPH_NO_WARMUP",
    "FASTFIND_REFS_BACKEND",
    "GLYPH_REFS_BACKEND",
    "FASTFIND_RUST_BIN",
    "GLYPH_RUST_BIN",
    "FASTFIND_TYPESCRIPT_BIN",
    "GLYPH_TYPESCRIPT_BIN",
    "FASTFIND_PYTHON_BIN",
    "GLYPH_PYTHON_BIN",
    "FASTFIND_GO_BIN",
    "GLYPH_GO_BIN",
    "FASTFIND_CPP_BIN",
    "GLYPH_CPP_BIN",
    "FASTFIND_RUBY_BIN",
    "GLYPH_RUBY_BIN",
    "FASTFIND_BASH_BIN",
    "GLYPH_BASH_BIN",
];

fn daemon_disabled() -> bool {
    env_compat("NO_DAEMON").is_some_and(|v| v == "1")
}

fn current_uid() -> u32 {
    fs::metadata("/proc/self")
        .map(|m| m.uid())
        .unwrap_or(u32::MAX)
}

fn socket_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR").filter(|v| !v.is_empty()) {
        PathBuf::from(dir).join("fastfind")
    } else {
        std::env::temp_dir().join(format!("fastfind-{}", current_uid()))
    }
}

/// Soket dizininin kullanıcıya ait, symlink olmayan ve 0700 izinli olduğunu
/// doğrular/gerekirse oluşturur. Güvenli değilse None (çağıran doğrudan çalışır).
fn secure_socket_dir() -> Option<PathBuf> {
    let dir = socket_dir();
    let uid = current_uid();
    match fs::symlink_metadata(&dir) {
        Ok(md) => {
            if md.file_type().is_symlink() || !md.is_dir() || md.uid() != uid {
                return None;
            }
        }
        Err(e) if e.kind() == ErrorKind::NotFound => {
            let parent = dir.parent()?;
            if !parent.is_dir() {
                return None;
            }
            let mut builder = DirBuilder::new();
            builder.mode(0o700);
            builder.create(&dir).ok()?;
            let md = fs::symlink_metadata(&dir).ok()?;
            if md.file_type().is_symlink() || !md.is_dir() || md.uid() != uid {
                return None;
            }
        }
        Err(_) => return None,
    }
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).ok()?;
    Some(dir)
}

fn socket_path_in(root: &Path, dir: &Path) -> Option<PathBuf> {
    let canonical = fs::canonicalize(root).ok()?;
    let mut hasher = DefaultHasher::new();
    canonical.to_string_lossy().hash(&mut hasher);
    env!("CARGO_PKG_VERSION").hash(&mut hasher);
    // Yeniden derlenen ikili eski daemon'a bağlanmasın: ikili boyutu/değişim zamanı da anahtarda.
    if let Ok(exe) = std::env::current_exe()
        && let Ok(md) = fs::metadata(exe)
    {
        md.len().hash(&mut hasher);
        if let Ok(mtime) = md.modified()
            && let Ok(d) = mtime.duration_since(UNIX_EPOCH)
        {
            d.as_nanos().hash(&mut hasher);
        }
    }
    // Proje ayarları değişince yeni oturum yeni daemon'a gitsin.
    for rel in [".serena/project.yml", ".serena/project.local.yml"] {
        let p = canonical.join(rel);
        if let Ok(md) = fs::symlink_metadata(&p)
            && md.file_type().is_file()
            && let Ok(bytes) = fs::read(&p)
        {
            rel.hash(&mut hasher);
            bytes.hash(&mut hasher);
        }
    }
    // Farklı ayarlarla başlatılan oturumlar aynı daemon'u yanlışlıkla paylaşmasın.
    for key in DAEMON_ENV_KEYS {
        key.hash(&mut hasher);
        std::env::var_os(key).unwrap_or_default().hash(&mut hasher);
    }
    Some(dir.join(format!("p-{:016x}.sock", hasher.finish())))
}

fn validate_socket_path(socket: &Path) -> Result<()> {
    let dir = secure_socket_dir().context("daemon: socket directory is not secure")?;
    let parent = socket
        .parent()
        .context("daemon: socket path has no parent directory")?;
    if parent != dir {
        bail!("daemon: socket must be inside {}", dir.display());
    }
    let Some(name) = socket.file_name().and_then(|n| n.to_str()) else {
        bail!("daemon: invalid socket file name");
    };
    if !name.starts_with("p-") || !name.ends_with(".sock") || name.contains('/') {
        bail!("daemon: invalid socket file name");
    }
    Ok(())
}

/// Çalışan daemon'a bağlan; yoksa aynı ikiliyi gizli daemon modunda başlatıp
/// kısa süre bağlanmayı dene. Başarısız olursa None (çağıran doğrudan çalışır).
pub async fn connect_or_start(root: &Path) -> Option<UnixStream> {
    if daemon_disabled() {
        return None;
    }
    let canonical = fs::canonicalize(root).ok()?;
    let dir = secure_socket_dir()?;
    let path = socket_path_in(&canonical, &dir)?;
    if let Ok(stream) = UnixStream::connect(&path).await {
        return Some(stream);
    }
    let exe = std::env::current_exe().ok()?;
    let mut cmd = tokio::process::Command::new(exe);
    cmd.arg("__mcp-daemon")
        .arg("--project")
        .arg(&canonical)
        .arg("--socket")
        .arg(&path)
        .current_dir(&canonical)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    cmd.process_group(0);
    let _child = cmd.spawn().ok()?;
    for _ in 0..30 {
        if let Ok(stream) = UnixStream::connect(&path).await {
            return Some(stream);
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    None
}

/// Gizli `__mcp-daemon` alt komutunun argümanlarını çözüp daemon'u çalıştırır.
pub async fn run_daemon_from_args() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(2).collect();
    let mut project: Option<PathBuf> = None;
    let mut socket: Option<PathBuf> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--project" => {
                i += 1;
                project = args.get(i).map(PathBuf::from);
            }
            "--socket" => {
                i += 1;
                socket = args.get(i).map(PathBuf::from);
            }
            _ => {}
        }
        i += 1;
    }
    let project = project.context("daemon: missing --project")?;
    let socket = socket.context("daemon: missing --socket")?;
    run_daemon(&project, &socket).await
}

fn spawn_connection(stream: UnixStream, engine: &Arc<Engine>, active: &Arc<AtomicUsize>) {
    active.fetch_add(1, Ordering::SeqCst);
    let eng = engine.clone();
    let active_clone = active.clone();
    tokio::spawn(async move {
        let (reader, writer) = stream.into_split();
        let _ = mcp::run_io(eng, reader, Box::new(writer)).await;
        active_clone.fetch_sub(1, Ordering::SeqCst);
    });
}

async fn run_daemon(root: &Path, socket: &Path) -> Result<()> {
    validate_socket_path(socket)?;
    // Mevcut canlı daemon varsa yeni süreç açma; bayat soketi yalnızca
    // bağlantı reddedildiğinde temizle (canlı soketi yanlışlıkla silme).
    match UnixStream::connect(socket).await {
        Ok(_) => return Ok(()),
        Err(e) if matches!(e.kind(), ErrorKind::ConnectionRefused | ErrorKind::NotFound) => {
            if socket.exists() {
                let _ = fs::remove_file(socket);
            }
        }
        Err(_) => return Ok(()),
    }

    let canonical = fs::canonicalize(root)?;
    // Engine hazır olmadan soket yayınlama; başlatma hatasında istemci bağlanıp EOF almasın.
    let engine = Engine::new_shared(&canonical, canonical.clone())?;
    let listener = match UnixListener::bind(socket) {
        Ok(l) => l,
        Err(e) => {
            // Yarışı başka daemon kazandıysa ona bağlanılabilir; bu süreç çıkar.
            if UnixStream::connect(socket).await.is_ok() {
                return Ok(());
            }
            return Err(e).with_context(|| format!("daemon: failed to bind {}", socket.display()));
        }
    };
    let _ = fs::set_permissions(socket, fs::Permissions::from_mode(0o600));
    engine.warm_up().await;

    let idle_secs = env_compat("DAEMON_IDLE_SECS")
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|v| *v > 0)
        .unwrap_or(DEFAULT_IDLE_SECS);
    let idle = Duration::from_secs(idle_secs);
    let tick = idle.min(Duration::from_secs(10));
    // 0 => dil sunucusu boşta kapatma kapalı.
    let lsp_idle_secs = env_compat("LSP_IDLE_SECS")
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(DEFAULT_LSP_IDLE_SECS);
    let active = Arc::new(AtomicUsize::new(0));
    let mut idle_since: Option<Instant> = None;
    let mut daemon_tick = tokio::time::interval(tick);
    daemon_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut lsp_tick = tokio::time::interval(Duration::from_secs(1));
    lsp_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        tokio::select! {
            res = listener.accept() => {
                match res {
                    Ok((stream, _addr)) => {
                        idle_since = None;
                        spawn_connection(stream, &engine, &active);
                    }
                    Err(_) => {
                        // Geçici accept hatası daemon'u düşürmesin.
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                }
            }
            _ = lsp_tick.tick() => {
                if lsp_idle_secs > 0 {
                    engine
                        .shutdown_idle_language_servers(Duration::from_secs(lsp_idle_secs))
                        .await;
                }
            }
            _ = daemon_tick.tick() => {
                if active.load(Ordering::SeqCst) != 0 {
                    idle_since = None;
                } else {
                    let since = *idle_since.get_or_insert_with(Instant::now);
                    if since.elapsed() >= idle {
                        // Boşta çıkış anında bekleyen bir bağlantı olabilir; kısa bir
                        // kabul penceresi tanı.
                        match tokio::time::timeout(Duration::from_millis(100), listener.accept()).await {
                            Ok(Ok((stream, _addr))) => {
                                idle_since = None;
                                spawn_connection(stream, &engine, &active);
                            }
                            _ => break,
                        }
                    }
                }
            }
        }
    }
    drop(listener);
    let _ = fs::remove_file(socket);
    engine.shutdown().await;
    Ok(())
}

/// MCP stdio istemcisi ile daemon arasında ham satır baytlarını aktarır.
/// İstemci kapanınca yazma yarısını kapatır ve kalan yanıtları bekler.
pub async fn run_proxy(stream: UnixStream) -> Result<()> {
    let (reader, mut writer) = stream.into_split();
    let mut socket_reader = BufReader::new(reader);
    let mut stdin = BufReader::new(tokio::io::stdin());
    let mut stdout = BufWriter::new(tokio::io::stdout());
    let mut from_client = String::new();
    let mut from_daemon = String::new();
    let mut stdin_open = true;

    loop {
        if stdin_open {
            tokio::select! {
                res = stdin.read_line(&mut from_client) => {
                    match res {
                        Ok(0) => {
                            stdin_open = false;
                            let _ = writer.shutdown().await;
                        }
                        Ok(_) => {
                            writer.write_all(from_client.as_bytes()).await?;
                            writer.flush().await?;
                            from_client.clear();
                        }
                        Err(e) => return Err(e.into()),
                    }
                }
                res = socket_reader.read_line(&mut from_daemon) => {
                    match res {
                        Ok(0) => break,
                        Ok(_) => {
                            stdout.write_all(from_daemon.as_bytes()).await?;
                            stdout.flush().await?;
                            from_daemon.clear();
                        }
                        Err(e) => return Err(e.into()),
                    }
                }
            }
        } else {
            let n = socket_reader.read_line(&mut from_daemon).await?;
            if n == 0 {
                break;
            }
            stdout.write_all(from_daemon.as_bytes()).await?;
            stdout.flush().await?;
            from_daemon.clear();
        }
    }
    Ok(())
}
