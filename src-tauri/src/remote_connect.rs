//! 一键远程连接（agent 远程跑）：把「手动三步」收口成一步。
//!
//! 用户在设置里填 `host / port / username / remote_path`，点「连接」后这里：
//!   1) 准备**自包含运行时**：node 发行包 + `@earendil-works/pi-coding-agent`
//!      npm tarball + `remote-bridge.js`（源在 `src-tauri/vendor/`，编译进二进制）；
//!   2) SSH 上传到远端 `~/.helix/.runtime-<ts>/`，解压安装到 `~/.helix/runtime/`；
//!   3) 用**随包 node** 在远端后台起 bridge，并把 `PI_CLI/PI_ARGS` 指向随包 pi；
//!   4) 本机开 `ssh -N -L <本地口>:127.0.0.1:<远端口> user@host`（进程内持 Child）；
//!   5) 写 config.yaml：`pi.remote_rpc = "127.0.0.1:<本地口>"` + `pi.remote_cwd = <远端路径>`；
//!   6) 触发 gateway 重启，远端模式自动生效。
//!
//! 设计对齐 ZCode：远端**不需要预装 node / pi**，runtime 随连接分发。与 ZCode
//! 的差别是我们不维护多平台 CDN 发行包，而是连接时按远端 `uname` 选
//! nodejs.org 官方 tarball + npm registry 的 pi tarball，缓存在本机数据目录后
//! 经 SSH stdin 上传。协议层（`cwd:` 握手 + JSONL）完全不变。
//!
//! 「取消」清掉 5)、杀掉本机隧道；远端 bridge 随 stdin EOF 自退，runtime
//! 留在 `~/.helix/runtime/` 供下次复用。

use std::fs::{File, OpenOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::Mutex;
#[cfg(windows)]
use std::os::windows::process::CommandExt;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use sha2::{Digest, Sha256};
use tauri::State;
use std::sync::Arc;
use serde_json::{json, Value};

use crate::state::AppState;
use crate::ssh::{apply_auth_env, detach_window, ssh_opts_for, SshAuth};

/// 本机 ssh -L 隧道子进程（`ssh -N -L ...`）。进程内 static，重复连接先杀旧。
/// Helix 退出靠 OS 随控制台回收（Tauri 无干净的 process-exit 钩子，不强求）。
static REMOTE_TUNNEL: std::sync::OnceLock<Mutex<Option<Child>>> =
    std::sync::OnceLock::new();

/// 记住当前隧道的目标（供 `remote_tunnel_status` 展示）。
static REMOTE_TUNNEL_TARGET: std::sync::OnceLock<Mutex<Option<RemoteTunnelTarget>>> =
    std::sync::OnceLock::new();

#[derive(Clone)]
struct RemoteTunnelTarget {
    remote_host: String,
    remote_port: u32,
    username: String,
    local_port: u32,
}

/// 持久化的隧道目标（**不含任何凭证**）。
///
/// 为什么需要它：Helix 重启后本机隧道子进程必然不在（`tunnel_state()` 是进程
/// 内存），但「上次连的是哪台」必须留下来——前端拿 host/port/username 去自己
/// 的服务器列表（凭证在 safeStorage 里）找对应项并自动重连；`remote_tunnel_status`
/// 也靠它区分「从没配过远程」和「配了远程但隧道没起来」。密码/私钥一律不落这里。
fn persisted_tunnel_target_path() -> Option<std::path::PathBuf> {
    Some(crate::paths::helix_data_dir().join("remote-tunnel.json"))
}

fn persist_tunnel_target(t: &RemoteTunnelTarget) {
    let Some(path) = persisted_tunnel_target_path() else {
        return;
    };
    let snapshot = json!({
        "remote_host": t.remote_host,
        "remote_port": t.remote_port,
        "username": t.username,
        "local_port": t.local_port,
    });
    let _ = std::fs::write(path, snapshot.to_string());
}

fn load_persisted_tunnel_target() -> Option<RemoteTunnelTarget> {
    let path = persisted_tunnel_target_path()?;
    let raw = std::fs::read_to_string(&path).ok()?;
    let v: Value = serde_json::from_str(&raw).ok()?;
    Some(RemoteTunnelTarget {
        remote_host: v.get("remote_host")?.as_str()?.to_string(),
        remote_port: v.get("remote_port")?.as_u64()? as u32,
        username: v.get("username")?.as_str()?.to_string(),
        local_port: v.get("local_port")?.as_u64()? as u32,
    })
}

fn forget_persisted_tunnel_target() {
    if let Some(path) = persisted_tunnel_target_path() {
        let _ = std::fs::remove_file(path);
    }
}

/// 远端 `remote-bridge.js` 的监听端口。它和 SSH 端口是**两回事**：隧道必须是
/// `<本地口>:127.0.0.1:<这个口>`。早先误把 SSH 端口当转发目标，本地 connect
/// 打到远端 sshd —— TCP 握手成功、sshd 把 `cwd:` 握手行当垃圾直接关连接，网关
/// 只看到「pi 进程秒退」，冷却 30s 后静默回退本地 pi。表现就是：UI 里选的是
/// 远程项目，agent 却在本地跑。
const BRIDGE_PORT: u32 = 18800;

/// 随包 runtime 的默认版本与下载源。都可以在 config.yaml 的 `pi:` 块覆盖：
///   remote_node_version: "v22.23.5"
///   remote_node_base_url: "https://npmmirror.com/mirrors/node"
///   remote_pi_tarball: "https://registry.npmmirror.com/.../pi-coding-agent-x.y.z.tgz"
///   remote_pi_version: "1.7.0"   # 不配 tarball 时按此版本拼直链，默认不联网查最新版
/// 环境变量 `HELIX_REMOTE_FORCE_RUNTIME=1` 可强制重装（调试用）。
/// 注意：pi 的 engines.node >= 22.19.0，ZCode 自带的 22.16.0 不满足。
/// 默认走国内 npmmirror：实测 nodejs.org / npmjs.org 在部分网络下直连超时，
/// 会把连接流程挂死在「连接中」（镜像实测 node 56MB 约 3s）。
const DEFAULT_NODE_VERSION: &str = "v22.23.5";
const DEFAULT_NODE_BASE_URL: &str = "https://npmmirror.com/mirrors/node";
const REMOTE_RUNTIME_REL: &str = ".helix/runtime";
const PI_MIN_NODE: (u32, u32) = (22, 19);

/// 连接流程阶段日志：写到 <data>/remote-connect.log，带相对毫秒时间戳。
/// 用于定位「连接中」卡在哪一步（下载 / 上传 / 解压 / 起 bridge / 开隧道）。
fn trace(msg: &str) {
    use std::sync::OnceLock;
    static T0: OnceLock<SystemTime> = OnceLock::new();
    let start = *T0.get_or_init(SystemTime::now);
    let ms = start
        .elapsed()
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let line = format!("[{:>6}ms] {msg}\n", ms);
    let path = crate::paths::helix_data_dir().join("remote-connect.log");
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = f.write_all(line.as_bytes());
    }
}

/// 解析 `v22.23.5` / `22.19.0-nightly` 之类的版本串，比较时只看 major.minor。
fn node_version_tuple(v: &str) -> Option<(u32, u32)> {
    let s = v.trim().trim_start_matches('v');
    let mut it = s.split('.');
    let major: u32 = it.next()?.parse().ok()?;
    let minor: u32 = it.next()?.split('-').next()?.parse().ok()?;
    Some((major, minor))
}

fn node_supports_pi(v: &str) -> bool {
    node_version_tuple(v)
        .map(|t| t >= PI_MIN_NODE)
        .unwrap_or(false)
}

fn tunnel_state() -> &'static Mutex<Option<Child>> {
    REMOTE_TUNNEL.get_or_init(|| Mutex::new(None))
}

fn tunnel_target_state() -> &'static Mutex<Option<RemoteTunnelTarget>> {
    REMOTE_TUNNEL_TARGET.get_or_init(|| Mutex::new(None))
}

/// bridge 源随二进制编译（`src-tauri/vendor/remote-bridge.js` 是唯一权威副本）：
/// dev 和打包后都拿到同一份内容，不依赖磁盘上的仓库布局。
/// 打包版过去找不到 repo 根的那个文件，远程连接只在 dev 可用 —— 现在不会了。
const REMOTE_BRIDGE_JS: &str = include_str!("../vendor/remote-bridge.js");

/// 写出 bridge 并返回本地路径（scp 只吃真实文件，不接受内存里的字符串）。
/// 内容相同就不写，稳态连接不碰磁盘。
fn materialize_remote_bridge() -> Result<std::path::PathBuf, String> {
    let path = crate::paths::helix_data_dir()
        .join("bridge")
        .join("remote-bridge.js");
    if std::fs::read_to_string(&path)
        .ok()
        .as_deref()
        .is_some_and(|existing| existing == REMOTE_BRIDGE_JS)
    {
        return Ok(path);
    }
    crate::config::atomic_write(&path, REMOTE_BRIDGE_JS)
        .map_err(|e| format!("写出 bridge 到 {} 失败: {e}", path.display()))?;
    Ok(path)
}

/// 从 18800 起探测一个可绑定的本地口（避免与既有进程冲突）。
fn pick_local_port() -> Result<u32, String> {
    for port in 18800..18899u16 {
        if std::net::TcpListener::bind(("127.0.0.1", port)).is_ok() {
            return Ok(port as u32);
        }
    }
    Err("找不到可用本地口（18800-18899 全被占）".to_string())
}

/// 杀掉本机隧道（若存在）。不杀远端 bridge —— 它随 stdin EOF 自退。
fn kill_tunnel() {
    {
        let mut t = tunnel_state().lock().unwrap();
        if let Some(mut child) = t.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
    *tunnel_target_state().lock().unwrap() = None;
}

/// 一条 `-o` 串：短超时 + 关 host key 检查 + 按认证方式追加选项（见 ssh.rs）。
fn ssh_opts(auth: &SshAuth) -> Vec<String> {
    ssh_opts_for(auth)
}

// ── 随包 runtime：下载 / 缓存 / 上传 / 安装 ─────────────────────────────

fn pi_config_value(key: &str) -> Option<String> {
    let yaml = std::fs::read_to_string(crate::config::config_yaml_path()).ok()?;
    let block = crate::config::read_yaml_block(&yaml, "pi");
    let v = block.get(key)?.as_str()?.trim();
    if v.is_empty() {
        None
    } else {
        Some(v.to_string())
    }
}

fn remote_node_version() -> String {
    pi_config_value("remote_node_version").unwrap_or_else(|| DEFAULT_NODE_VERSION.to_string())
}

fn node_tarball_url(version: &str, base: &str, os: &str, arch: &str) -> String {
    format!(
        "{}/{}/node-{}-{}-{}.tar.gz",
        base.trim_end_matches('/'),
        version,
        version,
        os,
        arch
    )
}

/// pi 是平台无关的 npm 包。优先级：环境变量 > config.yaml > 固定版本直链。
///
/// 关键：**默认不再联网查 registry 的 latest**。那个 metadata 请求在部分网络
/// 下会挂死（曾导致「第 3 步点连接后永久连接中」），而 pi 版本本来就不必每次
/// 连接都取最新——固定版本 + 本机缓存即可，要升级改一行常量或写 config。
const DEFAULT_PI_VERSION: &str = "1.7.0";
const PI_TARBALL_BASE: &str = "https://registry.npmmirror.com/@earendil-works/pi-coding-agent/-";

/// pi 的扩展加载器在运行时 `require("jiti/static")`（见 pi 包里的
/// `dist/core/extensions/jiti-static-loader.js`）。pi 的 npm tarball **不带**
/// `node_modules`，而随包 runtime 只解压 tarball，所以远端永远缺 jiti —— 一旦
/// 有任何扩展（包括我们镜像过去的），pi 启动即 `Cannot find module 'jiti'` 退出。
/// jiti 版本与 pi 1.7.0 的 dependency 对齐。
const DEFAULT_JITI_VERSION: &str = "2.7.0";
const JITI_TARBALL_BASE: &str = "https://registry.npmmirror.com/jiti/-";

fn resolve_pi_tarball_url() -> Result<String, String> {
    if let Ok(u) = std::env::var("HELIX_REMOTE_PI_TARBALL") {
        if !u.trim().is_empty() {
            return Ok(u.trim().to_string());
        }
    }
    if let Some(u) = pi_config_value("remote_pi_tarball") {
        return Ok(u);
    }
    let version = pi_config_value("remote_pi_version").unwrap_or_else(|| DEFAULT_PI_VERSION.to_string());
    let version = version.trim().trim_start_matches('v');
    Ok(format!(
        "{}/pi-coding-agent-{version}.tgz",
        PI_TARBALL_BASE.trim_end_matches('/')
    ))
}

fn resolve_jiti_tarball_url() -> String {
    if let Ok(u) = std::env::var("HELIX_REMOTE_JITI_TARBALL") {
        if !u.trim().is_empty() {
            return u.trim().to_string();
        }
    }
    if let Some(u) = pi_config_value("remote_jiti_tarball") {
        return u;
    }
    let version = pi_config_value("remote_jiti_version")
        .unwrap_or_else(|| DEFAULT_JITI_VERSION.to_string());
    format!(
        "{}/jiti-{}.tgz",
        JITI_TARBALL_BASE.trim_end_matches('/'),
        version.trim().trim_start_matches('v'),
    )
}

fn cached_download(url: &str, hint: &str) -> Result<PathBuf, String> {
    let dir = crate::paths::helix_data_dir().join("runtime-cache");
    std::fs::create_dir_all(&dir)
        .map_err(|e| format!("创建 runtime 缓存目录失败: {e}"))?;
    let name = format!(
        "{}-{}",
        &hex::encode(Sha256::digest(url.as_bytes()))[..16],
        hint
    );
    let path = dir.join(&name);
    if path.is_file()
        && std::fs::metadata(&path)
            .map(|m| m.len() > 0)
            .unwrap_or(false)
    {
        return Ok(path);
    }
    let tmp = dir.join(format!("{name}.part"));
    // 用系统 curl.exe 下载而**不是** reqwest：实测 reqwest 在本机持有的注入式
    // HTTP_PROXY（端口每次启动都变）下会在 .send() 阶段无限挂起，即便设了
    // .no_proxy() + timeout 也不返回；curl -fL --noproxy '*' 同一 URL 稳定 3s。
    trace(&format!("curl 下载发起: {url}"));
    let out = {
        let mut c = Command::new("curl");
        c.arg("-fL")
            .arg("--connect-timeout").arg("10")
            .arg("--max-time").arg("180")
            .arg("--noproxy").arg("*")
            .arg("-o").arg(&tmp)
            .arg(url);
        #[cfg(windows)]
        detach_window(&mut c);
        c.output()
    }
    .map_err(|e| {
        trace(&format!("curl 启动失败: {e}"));
        format!("启动 curl 下载失败（需系统 curl.exe）: {e}")
    })?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        trace(&format!("curl 下载失败: {}", err.trim()));
        return Err(format!("下载 {url} 失败: {}", err.trim()));
    }
    trace("curl 下载完成");
    std::fs::rename(&tmp, &path).map_err(|e| format!("提交缓存失败: {e}"))?;
    Ok(path)
}

#[derive(Clone)]
struct RemoteInfo {
    home: String,
    uname: String,
    os: String,
    arch: String,
    tar_path: String,
    libc: String,
}

fn node_target(os: &str, arch: &str) -> Result<(String, String), String> {
    let o = match os.trim().to_ascii_lowercase().as_str() {
        "linux" => "linux",
        "darwin" => "darwin",
        other => {
            return Err(format!(
                "暂不支持的远端系统 {other}（只支持 Linux / Darwin）"
            ))
        }
    };
    let a = match arch.trim().to_ascii_lowercase().as_str() {
        "x86_64" | "amd64" => "x64",
        "aarch64" | "arm64" => "arm64",
        other => return Err(format!("暂不支持的远端架构 {other}（只支持 x64 / arm64）")),
    };
    Ok((o.to_string(), a.to_string()))
}

fn ssh_exec_capture(
    cmd: &str,
    host: &str,
    port: u32,
    username: &str,
    auth: &SshAuth,
) -> Result<String, String> {
    let opts = ssh_opts(auth);
    let out = {
        let mut c = Command::new("ssh");
        c.args(&opts)
            .arg("-p")
            .arg(port.to_string())
            .arg(format!("{username}@{host}"))
            .arg(cmd);
        apply_auth_env(&mut c, auth);
        detach_window(&mut c);
        c.output()
    }
    .map_err(|e| format!("执行 ssh 失败: {e}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(format!("远端命令失败: {}", stderr.trim()));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn remote_info(
    host: &str,
    port: u32,
    username: &str,
    auth: &SshAuth,
) -> Result<RemoteInfo, String> {
    let probe = concat!(
        "echo HX_HOME=$HOME;",
        " echo HX_UNAME=$(uname -s);",
        " echo HX_ARCH=$(uname -m);",
        " echo HX_TAR=$(command -v tar 2>/dev/null);",
        " echo HX_LIBC=$(getconf GNU_LIBC_VERSION 2>/dev/null);",
        " true",
    );
    let out = ssh_exec_capture(probe, host, port, username, auth)?;
    let mut fields = std::collections::HashMap::new();
    for line in out.lines() {
        if let Some((k, v)) = line.trim().split_once('=') {
            fields.insert(k.to_string(), v.trim().to_string());
        }
    }
    let get = |k: &str| fields.get(k).cloned().unwrap_or_default();
    let (home, uname) = (get("HX_HOME"), get("HX_UNAME"));
    if home.is_empty() || uname.is_empty() {
        return Err("远端探测失败：拿不到 HOME / uname".to_string());
    }
    let (os, arch) = node_target(&uname, &get("HX_ARCH"))?;
    let tar_path = get("HX_TAR");
    if tar_path.is_empty() {
        return Err("远端没有 tar，无法解压 runtime".to_string());
    }
    Ok(RemoteInfo {
        home,
        uname,
        os,
        arch,
        tar_path,
        libc: get("HX_LIBC"),
    })
}

fn upload_file_via_ssh(
    local: &Path,
    remote_path: &str,
    host: &str,
    port: u32,
    username: &str,
    auth: &SshAuth,
) -> Result<(), String> {
    let opts = ssh_opts(auth);
    let mut child = {
        let mut c = Command::new("ssh");
        c.args(&opts)
            .arg("-p")
            .arg(port.to_string())
            .arg(format!("{username}@{host}"))
            .arg(format!("cat > {}", shell_quote(remote_path)));
        apply_auth_env(&mut c, auth);
        detach_window(&mut c);
        c.stdin(std::process::Stdio::piped())
            .spawn()
            .map_err(|e| format!("上传 {remote_path} 失败: {e}"))?
    };
    {
        let mut bytes = File::open(local).map_err(|e| format!("读取 {local:?} 失败: {e}"))?;
        if let Some(si) = child.stdin.as_mut() {
            io::copy(&mut bytes, si).map_err(|e| format!("上传 {local:?} 中断: {e}"))?;
        }
    }
    let status = child
        .wait_with_output()
        .map_err(|e| format!("等待上传 {remote_path} 失败: {e}"))?;
    if !status.status.success() {
        return Err(format!(
            "上传 {remote_path} 失败: {}",
            String::from_utf8_lossy(&status.stderr).trim()
        ));
    }
    Ok(())
}

#[derive(Clone)]
struct RemoteRuntime {
    node: String,
    pi_cli: String,
    bridge: String,
}

/// 补齐远端 runtime 缺失的 `jiti`（pi 扩展加载器的外部依赖）。
///
/// 只解压 pi 的 npm tarball 得到的是「无 node_modules」的包，扩展一加载就会
/// `Cannot find module 'jiti'`。这里按需把 jiti 装进 `{runtime}/pi/node_modules/jiti`
/// —— Node 从 `dist/bundle/chunks/` 逐级上溯正好命中该目录。已存在则零成本返回。
fn ensure_remote_jiti(
    dir: &str,
    host: &str,
    port: u32,
    username: &str,
    auth: &SshAuth,
) -> Result<(), String> {
    let target = format!("{dir}/pi/node_modules/jiti");
    let check = format!(
        "test -f {}/package.json && echo __HX_JITI_READY__ || true",
        shell_quote(&target)
    );
    let out = ssh_exec_capture(&check, host, port, username, auth)?;
    if out.lines().any(|l| l.trim() == "__HX_JITI_READY__") {
        return Ok(());
    }

    trace("远端补装 jiti 开始");
    let url = resolve_jiti_tarball_url();
    trace(&format!("jiti_url={url}"));
    let tar = cached_download(&url, "jiti.tgz")?;
    let tmp = format!("{dir}/.jiti-install.tgz");
    upload_file_via_ssh(&tar, &tmp, host, port, username, auth)?;
    let cmd = format!(
        "set -e; mkdir -p {t}; tar -xzf {s} -C {t} --strip-components=1; rm -f {s}; test -f {t}/package.json",
        t = shell_quote(&target),
        s = shell_quote(&tmp),
    );
    ssh_exec_capture(&cmd, host, port, username, auth)?;
    trace("远端补装 jiti 完成");
    Ok(())
}

fn install_remote_runtime(
    info: &RemoteInfo,
    host: &str,
    port: u32,
    username: &str,
    auth: &SshAuth,
) -> Result<RemoteRuntime, String> {
    let dir = format!("{}/{}", info.home, REMOTE_RUNTIME_REL);
    let rt = RemoteRuntime {
        node: format!("{dir}/bin/node"),
        pi_cli: format!("{dir}/pi/dist/bundle/cli.js"),
        bridge: format!("{dir}/remote-bridge.js"),
    };
    let force = std::env::var("HELIX_REMOTE_FORCE_RUNTIME")
        .map(|v| v == "1")
        .unwrap_or(false);
    if !force {
        let check = format!(
            "test -x {} && test -f {} && test -f {} && echo READY || true",
            shell_quote(&rt.node),
            shell_quote(&rt.pi_cli),
            shell_quote(&rt.bridge),
        );
        let out = ssh_exec_capture(&check, host, port, username, auth)?;
        if out.lines().any(|l| l.trim() == "READY") {
            // 已装过的 runtime 也要验版本：pi 要求 node >= 22.19.0，
            // 早期默认 22.16.0 装出来的目录会被这里判为过期并重装。
            let installed = ssh_exec_capture(
                &format!("{} -v 2>/dev/null || true", shell_quote(&rt.node)),
                host,
                port,
                username,
                auth,
            )?;
            if node_supports_pi(&installed) {
                // 旧 runtime 可能是在「补 jiti」之前装的：这里按需补齐，避免为
                // 了一个 1MB 的依赖重传 56MB 的 node。失败不拦连接：没有扩展时
                // pi 不需要 jiti，交给后面的会话自检决定。
                if let Err(e) = ensure_remote_jiti(&dir, host, port, username, auth) {
                    trace(&format!("补装 jiti 失败（继续，交给会话自检）: {e}"));
                }
                return Ok(rt);
            }
        }
    }

    let version = remote_node_version();
    if !node_supports_pi(&version) {
        return Err(format!(
            "pi 需要 node >= 22.19.0，当前 pi.remote_node_version={version}；请在 config.yaml 调高"
        ));
    }
    let base = pi_config_value("remote_node_base_url")
        .unwrap_or_else(|| DEFAULT_NODE_BASE_URL.to_string());
    let node_url = node_tarball_url(&version, &base, &info.os, &info.arch);
    trace(&format!("node_url={node_url}"));
    trace("resolve_pi_tarball_url 开始");
    let pi_url = resolve_pi_tarball_url()?;
    trace(&format!("resolve_pi_tarball_url 完成 pi_url={pi_url}"));
    trace("下载 node.tar.gz 开始");
    let node_tar = cached_download(&node_url, "node.tar.gz")?;
    trace("下载 node.tar.gz 完成");
    trace("下载 pi.tgz 开始");
    let pi_tar = cached_download(&pi_url, "pi.tgz")?;
    trace("下载 pi.tgz 完成");
    let bridge_local = materialize_remote_bridge()?;

    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let staging = format!("{}/.helix/.runtime-{stamp}", info.home);
    trace("远端 mkdir staging 开始");
    ssh_exec_capture(
        &format!("mkdir -p {}", shell_quote(&staging)),
        host,
        port,
        username,
        auth,
    )?;
    trace("远端 mkdir staging 完成");
    trace("上传 node.tar.gz (56MB) 开始");
    upload_file_via_ssh(
        &node_tar,
        &format!("{staging}/node.tar.gz"),
        host,
        port,
        username,
        auth,
    )?;
    trace("上传 node.tar.gz 完成");
    trace("上传 pi.tgz 开始");
    upload_file_via_ssh(
        &pi_tar,
        &format!("{staging}/pi.tgz"),
        host,
        port,
        username,
        auth,
    )?;
    trace("上传 pi.tgz 完成");
    trace("上传 remote-bridge.js 开始");
    upload_file_via_ssh(
        &bridge_local,
        &format!("{staging}/remote-bridge.js"),
        host,
        port,
        username,
        auth,
    )?;
    trace("上传 remote-bridge.js 完成");

    let install_cmd = format!(
        "set -e; trap 'rm -rf {s}' EXIT; \
         mkdir -p {r}; tar -xzf {s}/node.tar.gz -C {r} --strip-components=1; \
         mkdir -p {p}; tar -xzf {s}/pi.tgz -C {p} --strip-components=1; \
         cp {s}/remote-bridge.js {b}; \
         {node} -v; test -f {cli}",
        s = shell_quote(&staging),
        r = shell_quote(&dir),
        p = shell_quote(&format!("{dir}/pi")),
        b = shell_quote(&rt.bridge),
        node = shell_quote(&rt.node),
        cli = shell_quote(&rt.pi_cli),
    );
    trace("远端解压安装 开始");
    ssh_exec_capture(&install_cmd, host, port, username, auth)?;
    trace("远端解压安装 完成");
    if let Err(e) = ensure_remote_jiti(&dir, host, port, username, auth) {
        trace(&format!("补装 jiti 失败（继续，交给会话自检）: {e}"));
    }
    Ok(rt)
}

/// 把 bridge 所需的 node / pi 常见目录补进 PATH。非交互 ssh（`ssh host "cmd"`）
/// 走的是 login shell，**不会** source `~/.bashrc`，于是 `~/.local/node-v24/bin`、
/// `~/.pi/agent/bin`、nvm、Homebrew 这些自定义安装位置全都丢了。这些目录名带 `~`，
/// 交给远端 shell 展开（`echo` 只打印、绝不执行它们，安全）。
fn remote_path_prelude() -> String {
    r#"export PATH="$HOME/.pi/agent/bin:$HOME/.local/node-v24/bin:$HOME/.npm-global/bin:/opt/homebrew/bin:/usr/local/bin:$PATH" 2>/dev/null; "#
        .to_string()
}

/// Step 2：用随包 node 在远端后台起 bridge。bridge / pi 都已装在 runtime 目录。
///
/// `PI_CLI` 指向随包 node，`PI_ARGS` 用**带双引号的单个字符串**指向 cli.js，
/// 这样 `remote-bridge.js` 的 `splitArgs()` 才能把含空格的路径当成一个参数。
fn start_remote_bridge(
    rt: &RemoteRuntime,
    host: &str,
    port: u32,
    username: &str,
    auth: &SshAuth,
) -> Result<(), String> {
    // 先杀可能残留的旧 bridge（端口冲突会让新 bridge 起不来）。
    // 坑位两个：
    //   1) `pkill -f "node remote-bridge.js"` —— 命令自身命令行含该串，会把正在
    //      执行它的 ssh 会话 shell 一起杀掉（exit 255，新 bridge 起不来）；
    //   2) `pkill -f "remote-bridge[.]js"` —— 远端 shell 不做 glob 展开，字面 ERE
    //      匹配不到 "remote-bridge.js"（实测 exit 1）。旧版靠 home 下有同名文件
    //      让 shell 展开，现在 bridge 装在 `.helix/runtime/` 里，这个前提没了。
    // 正确写法：`[r]` 字符类 —— pkill 的 ERE 能匹配真实进程，而 pkill 自己命令行
    // 里的字面串 `[r]emote-bridge.js` 匹配不上，不会自杀。
    let opts = ssh_opts(auth);
    let _ = {
        let mut c = Command::new("ssh");
        c.args(&opts)
            .arg("-p")
            .arg(port.to_string())
            .arg(format!("{username}@{host}"))
            .arg("pkill -f '[r]emote-bridge.js' || true");
        apply_auth_env(&mut c, auth);
        detach_window(&mut c);
        c.output()
    };

    let node_bin_dir = Path::new(&rt.node)
        .parent()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    let pi_args = format!("\"{}\" --mode rpc", rt.pi_cli);
    // 必须显式钉死 PORT/HOST 并清掉 BRIDGE_TOKEN：
    //   * remote-bridge.js 里 `PORT`/`HOST` 是 env 优先于 argv，远端若导出了
    //     PORT（部署机很常见）或 HOST，bridge 会监听别的端口/地址，隧道
    //     `127.0.0.1:18800` 自然连不上（TCP 能连到 ssh 但立刻被关）。
    //   * Helix 的客户端不发送 auth 行；远端若残留 BRIDGE_TOKEN，bridge 会
    //     静默拒绝每个连接，表现同样是“连上了但发消息就失败”。
    // bridge 只监听回环、外面还包着 SSH，清 token 不降低实际安全性。
    let start_cmd = format!(
        "{}export PORT={}; export HOST=127.0.0.1; unset BRIDGE_TOKEN; \
         export PATH={}:$PATH; export PI_CLI={}; export PI_ARGS={}; \
         nohup {} {} {} </dev/null > ~/remote-bridge.log 2>&1 &",
        remote_path_prelude(),
        BRIDGE_PORT,
        shell_quote(&node_bin_dir),
        shell_quote(&rt.node),
        shell_quote(&pi_args),
        shell_quote(&rt.node),
        shell_quote(&rt.bridge),
        BRIDGE_PORT,
    );
    let out = {
        let mut c = Command::new("ssh");
        c.args(&opts)
            .arg("-p")
            .arg(port.to_string())
            .arg(format!("{username}@{host}"))
            .arg(start_cmd);
        apply_auth_env(&mut c, auth);
        detach_window(&mut c);
        c.output()
    }
    .map_err(|e| format!("执行 ssh 失败: {e}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(format!("远端起 bridge 失败: {}", stderr.trim()));
    }

    // 等 bridge 真正绑定端口再返回：`nohup &` 的退出码只代表“已 fork”，进程
    // 随后可能因端口占用 / 环境变量 / ESM 解析失败而立刻退出。不校验就会变成
    // “连接成功，但发消息时隧道对端无人监听”的分裂状态。
    //
    // 用随包 node 做 TCP 探测（远端不一定有 ss/netstat）；最多重试 5 次。
    let js = format!(
        "require('net').connect({p},'127.0.0.1').on('connect',()=>process.exit(0)).on('error',()=>process.exit(1));setTimeout(()=>process.exit(2),3000)",
        p = BRIDGE_PORT
    );
    let verify_cmd = format!(
        "i=0; while [ $i -lt 5 ]; do \
           if {node} -e {js} >/dev/null 2>&1; then echo __HX_BRIDGE_UP__; break; fi; \
           i=$((i+1)); sleep 1; \
         done; \
         if [ $i -ge 5 ]; then echo __HX_BRIDGE_DOWN__; tail -n 40 ~/remote-bridge.log 2>/dev/null || true; fi",
        node = shell_quote(&rt.node),
        js = shell_quote(&js),
    );
    let verify = ssh_exec_capture(&verify_cmd, host, port, username, auth)?;
    if !verify.lines().any(|l| l.trim() == "__HX_BRIDGE_UP__") {
        let tail = verify
            .lines()
            .filter(|l| l.trim() != "__HX_BRIDGE_DOWN__")
            .collect::<Vec<_>>()
            .join("\n");
        return Err(format!(
            "远端 bridge 未监听 127.0.0.1:{}（隧道对端无人，发消息必然失败）。\n远端 ~/remote-bridge.log 末尾:\n{}",
            BRIDGE_PORT,
            if tail.trim().is_empty() {
                "（日志为空；可能是进程被立即杀掉）"
            } else {
                tail.trim()
            },
        ));
    }
    Ok(())
}

/// Step 3：本机开 `ssh -N -L <本地口>:127.0.0.1:<BRIDGE_PORT> user@host`，持 Child。
///
/// 两个端口别混：`port` 是 **SSH 端口**（`-p`，很多机器不是 22），远端那头的
/// 目标恒为 bridge 的监听口 `BRIDGE_PORT`。
fn open_tunnel(
    host: &str,
    port: u32,
    username: &str,
    local_port: u32,
    auth: &SshAuth,
) -> Result<(), String> {
    kill_tunnel();

    let mut cmd = Command::new("ssh");
    let forward = format!("{local_port}:127.0.0.1:{BRIDGE_PORT}");
    let port_str = port.to_string();
    let userhost = format!("{username}@{host}");
    let opts = ssh_opts(auth);
    let mut args: Vec<String> = opts.iter().map(|s| s.as_str().to_string()).collect();
    args.extend([
        "-N".into(),
        "-p".into(),
        port_str,
        "-o".into(),
        "ExitOnForwardFailure=yes".into(),
        "-L".into(),
        forward,
        userhost,
    ]);
    #[cfg(windows)]
    {
        cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW，不弹黑窗
    }
    apply_auth_env(&mut cmd, auth);
    cmd.args(&args);

    let child = cmd
        .spawn()
        .map_err(|e| format!("启动本机 ssh 隧道失败: {e}"))?;

    // 异步收尸，避免僵尸。
    {
        let mut t = tunnel_state().lock().unwrap();
        *t = Some(child);
    }
    let mut target = tunnel_target_state().lock().unwrap();
    *target = Some(RemoteTunnelTarget {
        remote_host: host.to_string(),
        // 这里记的是 **SSH 端点**（host:port + user），前端拿它反查「连的是列表
        // 里哪台服务器」（`matchActiveRemote` 比的就是 ExternalService.port）。
        // 隧道实际转发的目标端口是 BRIDGE_PORT，两者不是一回事，别混。
        remote_port: port,
        username: username.to_string(),
        local_port,
    });
    Ok(())
}

/// 取远端 bridge 日志末尾（pi 的 stderr 都写在里面）。失败时返回空串，不掩盖
/// 真正的自检错误。
fn fetch_remote_bridge_log(
    host: &str,
    port: u32,
    username: &str,
    auth: &SshAuth,
) -> String {
    ssh_exec_capture(
        "tail -n 80 ~/remote-bridge.log 2>/dev/null || true",
        host,
        port,
        username,
        auth,
    )
    .unwrap_or_default()
}

/// 连接后自检：通过本机隧道握手并跑一次 `get_state`，确认远端 pi 真的能启动。
///
/// 这一步专门堵「TCP/隧道都通，但远端 pi 一启动就崩」的分裂状态——`remote/probe`
/// 只探测本地监听口，`start_remote_bridge` 只探测远端 bridge 是否 bind，两者都
/// 看不到 pi 在加载扩展/配置后 400ms 退出。失败时调用方会带上远端 bridge 日志。
///
/// 超时（20s）**不判死**：首次加载扩展可能慢，交给后续真实会话；只把「连接被
/// 关闭」和 bridge 显式返回的 `bridge_error` 当成失败。
fn probe_remote_session(local_port: u32, remote_path: &str) -> Result<(), String> {
    let addr = format!("127.0.0.1:{local_port}");
    let mut stream = None;
    for _ in 0..50 {
        match TcpStream::connect(&addr) {
            Ok(s) => {
                stream = Some(s);
                break;
            }
            Err(_) => std::thread::sleep(Duration::from_millis(100)),
        }
    }
    let mut stream = stream.ok_or_else(|| format!("本机隧道 {addr} 未就绪"))?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(20)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));

    let cwd = if remote_path.trim().is_empty() {
        "~"
    } else {
        remote_path.trim()
    };
    let frame = format!(
        "cwd:{cwd}\n{{\"id\":\"helix-connect-probe\",\"type\":\"get_state\"}}\n"
    );
    stream
        .write_all(frame.as_bytes())
        .map_err(|e| format!("向远端 bridge 发送自检帧失败: {e}"))?;
    let _ = stream.flush();

    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => {
                return Err(
                    "远端 pi 启动后立即退出（连接被关闭，未返回任何响应）".to_string()
                )
            }
            Ok(_) => {}
            Err(e)
                if e.kind() == io::ErrorKind::WouldBlock
                    || e.kind() == io::ErrorKind::TimedOut =>
            {
                trace("远程自检 get_state 超时（20s），跳过强校验");
                return Ok(());
            }
            Err(e) => return Err(format!("读取远端自检响应失败: {e}")),
        }
        let record = line.trim();
        if record.is_empty() {
            continue;
        }
        let Ok(msg) = serde_json::from_str::<Value>(record) else {
            continue;
        };
        match msg.get("type").and_then(Value::as_str).unwrap_or_default() {
            "bridge_error" => {
                let m = msg
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("未知错误");
                return Err(format!("远端 bridge 拒绝会话: {m}"));
            }
            "response"
                if msg.get("id").and_then(Value::as_str) == Some("helix-connect-probe") =>
            {
                return Ok(())
            }
            _ => {}
        }
    }
}

/// Step 4：写 `pi.remote_rpc` + `pi.remote_cwd`，触发 gateway 重启。
fn write_remote_config(
    state: &Arc<AppState>,
    local_port: u32,
    remote_cwd: &str,
) -> Result<(), String> {
    let path = crate::config::config_yaml_path();
    let _guard = crate::config::config_write_lock();
    let yaml = std::fs::read_to_string(&path).unwrap_or_default();
    let mut updated =
        crate::config::set_yaml_key(&yaml, "pi.remote_rpc", &Value::String(format!("127.0.0.1:{local_port}")));
    updated = crate::config::set_yaml_key(&updated, "pi.remote_cwd", &Value::String(remote_cwd.to_string()));
    if updated != yaml {
        crate::config::atomic_write(&path, &updated)
            .map_err(|e| format!("写 config.yaml 失败: {e}"))?;
    }
    drop(_guard);
    crate::gateway::restart_gateway_soon(state, "远程连接（写 pi.remote_rpc / pi.remote_cwd）");
    Ok(())
}

/// 一键连接：安装随包 runtime + 远端起 bridge + 开隧道 + 写配置 + 重启 gateway。
// (async)：整个连接流程（SSH 探测 + 下载/上传 runtime + 开隧道）全是阻塞调用
// 调用，远端不可达时一次最多卡 10s+ —— 必须放到独立线程，不能堵主线程。
#[tauri::command(async)]
pub fn remote_connect(
    state: State<'_, Arc<AppState>>,
    host: String,
    port: u32,
    username: String,
    remote_path: String,
    auth_type: Option<String>,
    secret: Option<String>,
    mirror_providers: Option<Value>,
) -> Result<Value, String> {
    let port = if port == 0 { 212 } else { port };
    let remote_path = if remote_path.trim().is_empty() {
        "~".to_string()
    } else {
        remote_path.trim().to_string()
    };
    if host.trim().is_empty() {
        return Err("host 不能为空".to_string());
    }
    if username.trim().is_empty() {
        return Err("username 不能为空".to_string());
    }
    let host = host.trim().to_string();
    let username = username.trim().to_string();
    let auth = SshAuth::new(auth_type, secret);
    trace(&format!("remote_connect 开始 {username}@{host}:{port} auth={}", auth.auth_type));

    // 先验证 SSH 可达（复用 ssh_connect 的一次性探测，错误分类全）。
    crate::ssh::connect(&host, port, &username, &auth).map_err(|e| {
        trace(&format!("SSH 探测失败: {e}"));
        format!("SSH 到 {host}:{port} 失败: {e}")
    })?;
    trace("SSH 探测完成");

    let local_port = pick_local_port()?;

    // Step 1+2：准备随包 runtime（node + pi + bridge）并在远端启动 bridge。
    trace("remote_info 开始");
    let info = remote_info(&host, port, &username, &auth)?;
    trace(&format!("remote_info 完成 home={} os={} arch={}", info.home, info.os, info.arch));
    trace("install_remote_runtime 开始");
    let runtime = install_remote_runtime(&info, &host, port, &username, &auth)?;
    trace("install_remote_runtime 完成");
    trace("start_remote_bridge 开始");
    if let Err(e) = start_remote_bridge(&runtime, &host, port, &username, &auth) {
        trace(&format!("start_remote_bridge 失败: {e}"));
        return Err(e);
    }
    trace("start_remote_bridge 完成");
    // Step 3：本机隧道。
    trace("open_tunnel 开始");
    open_tunnel(&host, port, &username, local_port, &auth)?;
    trace("open_tunnel 完成");
    // 新隧道已就绪：清掉上一次失败留下的远端冷却，否则刚连上仍会被
    // remote/probe / spawn_process 判成“冷却中·不可达”。
    crate::pi_gateway::clear_remote_down();
    // Step 3.5：把本机 provider 镜像进远端 models.json。
    //
    // 必须早于 write_remote_config：那一步会重启 gateway，之后新建的远端实例
    // 才会快照到新的 models.json；晚写等于这一轮连接看不到镜像结果。
    //
    // 失败只降级成 mirrorError，绝不让连接失败：隧道和 bridge 已经起好了，
    // 镜像挂了只是「远端还没有本机的供应商」。
    let providers = mirror_providers
        .as_ref()
        .and_then(parse_mirror_providers)
        .unwrap_or_default();
    let (mirror, mirror_error) = if providers.is_empty() {
        (Value::Null, None)
    } else {
        match crate::remote_mirror::mirror_providers_to_remote(
            &host, port, &username, &auth, &providers,
        ) {
            Ok(r) => (
                json!({ "written": r.written, "skipped": r.skipped, "remotePath": r.remote_path }),
                None,
            ),
            Err(e) => (Value::Null, Some(e)),
        }
    };
    // Step 3.6：把本机 pi 扩展镜像到远端 `~/.pi/agent`。
    //
    // 和 provider 一样必须早于 write_remote_config：网关重启后新建的远端实例才会
    // 看到刚上传的 extensions 与新登记的 packages。失败也只降级成 extensionError，
    // 绝不打断已经起好的隧道/bridge。
    let mut mirrored_installed: Vec<String> = Vec::new();
    let (extensions, mut extension_error) =
        match crate::remote_extensions::mirror_extensions_to_remote(
            &info.home,
            &runtime.node,
            &runtime.pi_cli,
            &host,
            port,
            &username,
            &auth,
        ) {
            Ok(r) => {
                trace(&format!(
                    "扩展镜像完成 installed={:?} skipped={:?} failed={:?}",
                    r.installed, r.skipped, r.failed
                ));
                mirrored_installed = r.installed.clone();
                (
                    json!({
                        "installed": r.installed,
                        "skipped": r.skipped,
                        "failed": r.failed,
                        "remotePath": r.remote_path,
                    }),
                    None,
                )
            }
            Err(e) => (Value::Null, Some(e)),
        };
    // Step 3.7：端到端自检（在扩展镜像之后，验证的就是网关接下来要用的环境）。
    // 远端 pi 可能因扩展/配置/运行时问题在启动 ~400ms 后崩溃，此时隧道和 bridge
    // 都正常，只有真正跑一次 `get_state` 才能发现。失败时把远端 bridge 日志
    // （pi 的 stderr 在里面）一并带回，避免用户只看到笼统的 “process exited”。
    trace("remote 会话自检 开始");
    if let Err(e) = probe_remote_session(local_port, &remote_path) {
        trace(&format!("remote 会话自检 失败: {e}"));
        let log = fetch_remote_bridge_log(&host, port, &username, &auth);
        let log_text = || {
            if log.trim().is_empty() {
                "（日志为空；pi 可能在打印前就被杀掉）".to_string()
            } else {
                log.trim().to_string()
            }
        };
        if mirrored_installed.is_empty() {
            kill_tunnel();
            return Err(format!(
                "远端 pi 会话自检失败: {e}\n远端 ~/remote-bridge.log 末尾:\n{}",
                log_text()
            ));
        }
        // 镜像把远端 pi 弄挂了（常见：新扩展 import 失败）。回滚本次新装的扩展
        // 再自检一次——宁可少几个扩展，也不能让整条远程连接不可用。
        trace(&format!(
            "回滚本次新装扩展后重试: {:?}",
            mirrored_installed
        ));
        match crate::remote_extensions::rollback_extensions(
            &info.home,
            &mirrored_installed,
            &host,
            port,
            &username,
            &auth,
        ) {
            Ok(()) => {
                if probe_remote_session(local_port, &remote_path).is_ok() {
                    let msg = format!(
                        "以下扩展在远端加载失败，已自动回滚以保持连接可用: {}",
                        mirrored_installed.join(", ")
                    );
                    trace(&msg);
                    extension_error = Some(match extension_error.take() {
                        Some(prev) => format!("{prev}\n{msg}"),
                        None => msg,
                    });
                } else {
                    kill_tunnel();
                    return Err(format!(
                        "远端 pi 会话自检失败: {e}\n回滚本次新装扩展后仍然失败。\n远端 ~/remote-bridge.log 末尾:\n{}",
                        log_text()
                    ));
                }
            }
            Err(re) => {
                kill_tunnel();
                return Err(format!(
                    "远端 pi 会话自检失败: {e}\n尝试回滚扩展失败: {re}\n远端 ~/remote-bridge.log 末尾:\n{}",
                    log_text()
                ));
            }
        }
    }
    trace("remote 会话自检 完成");
    // 记住「上次连的是哪台」（不含凭证）：Helix 重启后隧道子进程不会自愈，
    // 前端靠这份记录 + 自己存的凭证自动重连（见 use-remote-tunnel-reconcile），
    // 远程对话的 resume 也要求隧道活着（见 pi_gateway 的远程 restore 分支）。
    if let Some(t) = tunnel_target_state().lock().unwrap().clone() {
        persist_tunnel_target(&t);
    }
    // Step 4+5：写配置 + 重启。
    let arc: Arc<AppState> = Arc::clone(&state);
    write_remote_config(&arc, local_port, &remote_path)?;

    Ok(json!({
        "ok": true,
        "local_port": local_port,
        "remote_host": host,
        "remote_port": port,
        "username": username,
        "remote_path": remote_path,
        "remote_os": info.os,
        "remote_arch": info.arch,
        "runtime_dir": runtime.node.trim_end_matches("/bin/node"),
        "mirror": mirror,
        "mirrorError": mirror_error,
        "extensions": extensions,
        "extensionError": extension_error,
    }))
}
/// 断开：清两个 config 键 + 杀本机隧道 + 重启 gateway。
#[tauri::command]
pub fn remote_disconnect(state: State<'_, Arc<AppState>>) -> Result<Value, String> {
    let path = crate::config::config_yaml_path();
    let _guard = crate::config::config_write_lock();
    let yaml = std::fs::read_to_string(&path).unwrap_or_default();
    let mut updated = crate::config::set_yaml_key(&yaml, "pi.remote_rpc", &Value::String(String::new()));
    updated = crate::config::set_yaml_key(&updated, "pi.remote_cwd", &Value::String(String::new()));
    if updated != yaml {
        crate::config::atomic_write(&path, &updated)
            .map_err(|e| format!("写 config.yaml 失败: {e}"))?;
    }
    drop(_guard);
    kill_tunnel();
    // 持久化的「上次连过哪台」一并清掉：用户显式断开后，重启不应再自动重连。
    forget_persisted_tunnel_target();
    let arc: Arc<AppState> = Arc::clone(&state);
    crate::gateway::restart_gateway_soon(&arc, "远程断开（清 pi.remote_rpc / pi.remote_cwd）");
    Ok(json!({ "ok": true }))
}

/// 远端目录不存在 / 不可读时脚本打的哨兵（区别于「目录空」的空输出）。
const NOT_A_DIR: &str = "__HELIX_NOT_A_DIR__";

/// 远端目录浏览：`ssh user@host "cd <path> && ls"`，返回子目录列表。
/// 走的是纯 SSH，**不依赖 bridge**，所以连接前（向导第 3 步）就能浏览。
///
/// `include_hidden` = 连 `.config` 这类点目录一起列出（`ls -A`，不含 `.` 与 `..`）。
#[tauri::command(async)]
pub fn remote_list_paths(
    host: String,
    port: u32,
    username: String,
    path: String,
    include_hidden: Option<bool>,
    auth_type: Option<String>,
    secret: Option<String>,
) -> Result<Value, String> {
    let port = if port == 0 { 212 } else { port };
    let path = if path.trim().is_empty() { "~".to_string() } else { path.trim().to_string() };
    let host = host.trim().to_string();
    let username = username.trim().to_string();
    if host.is_empty() || username.is_empty() {
        return Err("host / username 不能为空".to_string());
    }
    // 先 `cd` 再 `pwd -P`：目录校验和 `~`/相对路径 → 绝对路径一次搞定。回给前端的
    // `cwd` 因此永远是绝对路径，「上一步」退化成字符串裁剪，写进 config 的
    // `pi.remote_cwd` 也不再带 `~`（少一处远端展开的歧义）。
    // `ls -1p` 给目录加 `/` 后缀，比 bash 的 `[ -d ]` 稳（远端可能是 sh）；
    // grep 无匹配会 exit 1，用 `|| true` 兜住，否则空目录被误报成失败。
    let flags = if include_hidden.unwrap_or(false) { "-1Ap" } else { "-1p" };
    let ls_cmd = format!(
        "p={q}; if cd \"$p\" 2>/dev/null; then pwd -P; {{ ls {flags} 2>/dev/null | grep '/$' || true; }} | head -300; else echo {missing}; fi",
        q = shell_quote(&path),
        flags = flags,
        missing = NOT_A_DIR,
    );
    let auth = SshAuth::new(auth_type, secret);
    let opts = ssh_opts(&auth);
    let out = {
        let mut c = Command::new("ssh");
        c.args(&opts)
            .arg("-p")
            .arg(port.to_string())
            .arg(format!("{username}@{host}"))
            .arg(ls_cmd);
        apply_auth_env(&mut c, &auth);
        detach_window(&mut c);
        c.output()
    }
    .map_err(|e| format!("执行 ssh 失败: {e}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(format!("列目录失败: {}", stderr.trim()));
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let mut lines = stdout.lines().map(|l| l.trim_end_matches(['\r', '\n']));
    let cwd = match lines.next() {
        Some(c) if !c.starts_with(NOT_A_DIR) => c.to_string(),
        _ => return Err(format!("远端目录不存在或不可读: {path}")),
    };
    let entries: Vec<String> = lines
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty() && l.ends_with('/'))
        .map(|l| l.trim_end_matches('/').to_string())
        .collect();
    Ok(json!({ "cwd": cwd, "paths": entries }))
}

/// 把 shell 参数单引号化（防路径里有空格 / 元字符）。`~` 这种要保留原样让 shell 展开。
fn shell_quote(s: &str) -> String {
    if s == "~" || s.starts_with("~/") {
        return s.to_string();
    }
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// 步骤 2「连接体检」：一次 SSH 往返确认远端能接收随包 runtime。
///
/// 远端不再需要预装 node / pi，所以这里检查的是：SSH 可达、OS/架构受支持、
/// 有 `tar` 可解压、以及 glibc 版本（随包 Node 22 的下限是 2.28）。
/// `runtime_installed` 只用于 UI 提示「下次连接会复用/会上传」，不作为门禁。
#[tauri::command(async)]
pub fn remote_preflight(
    host: String,
    port: u32,
    username: String,
    auth_type: Option<String>,
    secret: Option<String>,
) -> Result<Value, String> {
    let port = if port == 0 { 212 } else { port };
    let host = host.trim().to_string();
    let username = username.trim().to_string();
    if host.is_empty() || username.is_empty() {
        return Err("host / username 不能为空".to_string());
    }
    let auth = SshAuth::new(auth_type, secret);
    crate::ssh::connect(&host, port, &username, &auth).map_err(|e| {
        // 诊断：认证失败时把「Helix 实际使用的凭据形状」带回 UI，用于区分
        // 「密码填错 / 粘贴混入不可见字符」与「服务端账号问题」。
        // 只显示长度 + 首尾各 2 字符 + 控制字符计数，不泄露完整密码。
        let s = auth.secret.trim();
        let head: String = s.chars().take(2).collect();
        let tail: String = s.chars().rev().take(2).collect();
        let ctrl = s.chars().filter(|c| c.is_control()).count();
        format!(
            "SSH 到 {host}:{port} 失败: {e} [诊断 auth={} 密码长度={} 开头={:?} 结尾={:?} 不可见字符={}]",
            auth.auth_type,
            s.chars().count(),
            head,
            tail,
            ctrl,
        )
    })?;

    let info = remote_info(&host, port, &username, &auth)?;
    let dir = format!("{}/{}", info.home, REMOTE_RUNTIME_REL);
    let check = format!(
        "test -x {}/bin/node && test -f {}/pi/dist/bundle/cli.js && test -f {}/remote-bridge.js && echo READY || true",
        shell_quote(&dir),
        shell_quote(&dir),
        shell_quote(&dir),
    );
    let out = ssh_exec_capture(&check, &host, port, &username, &auth)?;
    let runtime_installed = out.lines().any(|l| l.trim() == "READY");

    // Node 22 官方 Linux 构建需要 glibc >= 2.28；低版本只告警不拦截，
    // 因为用户可能已有可用 runtime，且报警不该阻止连接尝试。
    let mut warning = String::new();
    if info.os == "linux" && !info.libc.is_empty() {
        let low = info
            .libc
            .split_whitespace()
            .nth(1)
            .and_then(|v| v.split('.').nth(1))
            .and_then(|minor| minor.parse::<u32>().ok())
            .map(|minor| minor < 28)
            .unwrap_or(false);
        if low {
            warning = format!(
                "远端 glibc 为 {}，随包 Node {} 需要 2.28 以上，启动可能失败",
                info.libc,
                remote_node_version()
            );
        }
    }

    Ok(json!({
        "ok": true,
        "home": info.home,
        "uname": info.uname,
        "os": info.os,
        "arch": info.arch,
        "tar_path": info.tar_path,
        "libc": info.libc,
        "runtime_installed": runtime_installed,
        "runtime_dir": dir,
        "node_version": remote_node_version(),
        "warning": warning,
        "error": "",
    }))
}

/// 当前生效的远端项目目录（`pi.remote_cwd`），没配则 None。
fn current_remote_cwd() -> Option<String> {
    let yaml = std::fs::read_to_string(crate::config::config_yaml_path()).ok()?;
    let block = crate::config::read_yaml_block(&yaml, "pi");
    let v = block.get("remote_cwd")?.as_str()?.trim();
    if v.is_empty() {
        None
    } else {
        Some(v.to_string())
    }
}

/// 前端徽标：当前隧道状态。
#[tauri::command]
pub fn remote_tunnel_status() -> Value {
    let target: Option<RemoteTunnelTarget> = {
        let g = tunnel_target_state().lock().unwrap();
        g.as_ref().cloned()
    };
    // 进程内没有（刚重启 / 从没连过）：回落到持久化目标。它只说明「上次连过
    // 哪台」，此刻隧道必然没在跑（connected 仍为 false），但前端能凭
    // host/port/username 找到列表里对应的服务器并自动重连。
    let (target, persisted) = match target {
        Some(t) => (Some(t), false),
        None => (load_persisted_tunnel_target(), true),
    };
    let alive = {
        let mut t = tunnel_state().lock().unwrap();
        match t.as_mut() {
            Some(c) => c.try_wait().map(|s| s.is_none()).unwrap_or(true),
            None => false,
        }
    };
    match target {
        Some(tgt) => json!({
            "connected": alive,
            "local_port": tgt.local_port,
            "remote_host": tgt.remote_host,
            "remote_port": tgt.remote_port,
            "username": tgt.username,
            // 真实生效的远端目录。前端按它把会话归到 `remote://<id>/<路径>`，
            // 少了这个字段就只能记住「上一次点连接时填了啥」，重启应用即失真。
            "remote_path": current_remote_cwd(),
            // true = 这份目标是上次连接留下的落盘记录，当前隧道并未建立。
            "persisted": persisted,
        }),
        None => json!({ "connected": false }),
    }
}

/// 前端送来的镜像清单 → MirrorProvider。
///
/// 只做形状收窄，不做业务判断：空数组、缺字段、类型不对一律当「这项没给」，
/// 绝不上抛 —— 镜像失败不该把一次成功的远程连接变成失败。
fn parse_mirror_providers(raw: &Value) -> Option<Vec<crate::remote_mirror::MirrorProvider>> {
    let arr = raw.as_array()?;
    let out: Vec<crate::remote_mirror::MirrorProvider> = arr
        .iter()
        .filter_map(|p| {
            let s = |k: &str| p.get(k).and_then(Value::as_str).unwrap_or("");
            Some(crate::remote_mirror::MirrorProvider {
                name: s("name").to_string(),
                base_url: s("baseUrl").to_string(),
                api: s("api").to_string(),
                api_key: s("apiKey").to_string(),
                models: p.get("models").cloned().unwrap_or_else(|| json!([])),
            })
        })
        .collect();
    (!out.is_empty()).then_some(out)
}
