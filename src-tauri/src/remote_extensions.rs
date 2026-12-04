//! 把本机 pi 扩展镜像到远程机器的 `~/.pi/agent`。
//!
//! # 为什么需要
//!
//! 远程会话的 agent 跑在另一台机器自己的 pi 上，扩展清单读的是那台机器的
//! `~/.pi/agent/settings.json` + `~/.pi/agent/extensions/`。Helix 给远端装的是
//! **干净 runtime**（node + pi + bridge），本机装过的扩展（视觉读图、计划模式、
//! 提问增强……）对远端进程完全不可见。镜像就是把 `packages` 里的条目补过去：
//!
//! * `npm:<pkg>`：在远端用随包 node/pi 跑 `pi install npm:<pkg>`（会自己写
//!   `settings.json` 并装进 `~/.pi/agent/npm`）。
//! * `extensions/<name>` / 指向本机 `~/.pi/agent/extensions/**` 的绝对路径：
//!   用 `scp -r` 把目录上传到远端 `~/.pi/agent/extensions/<name>`，再把条目
//!   合并进远端 `settings.json` 的 `packages`。
//!
//! # 边界
//!
//! 1. **只合并、不覆盖。** 远端已有的扩展目录 / 同名 npm 包一律跳过并报告，
//!    不静默改写远端本来能用的环境。
//! 2. **失败不影响连接。** 上传/安装失败只记进报告，调用方降级成警告；隧道和
//!    bridge 已经起好了，缺几个扩展不该让整次远程连接失败。
//! 3. 只镜像 `packages` 里的字符串条目。对象条目（资源过滤 / 禁用标记）和
//!    `git:` / `https:` 等来源跳过并报告，避免写出语义不完整的配置。

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::{json, Value};

use crate::config::read_pi_settings;
use crate::paths::pi_agent_dir;
use crate::remote_mirror::ssh_run;
use crate::ssh::{apply_auth_env, detach_window, ssh_opts_for, SshAuth};

/// 一次扩展镜像的结果，回给前端展示（哪些装了、哪些远端已有而跳过、哪些失败）。
#[derive(Default)]
pub struct ExtensionReport {
    pub installed: Vec<String>,
    pub skipped: Vec<String>,
    pub failed: Vec<String>,
    /// 远端 settings.json 的真实绝对路径，用于告诉用户「写到哪了」。
    pub remote_path: String,
}

/// shell 参数单引号化（远端路径可能含空格 / 元字符）。
fn shell_quote(s: &str) -> String {
    if s == "~" || s.starts_with("~/") {
        return s.to_string();
    }
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// 统一路径写法：反斜杠转正斜杠、去掉 `./` 前缀，便于比较 `extensions/...`。
fn normalize_source(s: &str) -> String {
    let t = s.trim().replace('\\', "/");
    t.strip_prefix("./").unwrap_or(&t).to_string()
}

/// 从 `npm:<spec>` 里取包名（去掉版本号），用于判断远端是否已经装过。
fn npm_key(entry: &str) -> Option<String> {
    let spec = entry.trim().strip_prefix("npm:")?;
    let mut cut = None;
    for (i, ch) in spec.char_indices().skip(1) {
        if ch == '@' {
            cut = Some(i);
            break;
        }
    }
    let name = cut.map(|i| &spec[..i]).unwrap_or(spec);
    let name = name.trim();
    if name.is_empty() {
        None
    } else {
        Some(name.to_string())
    }
}

/// 本机要镜像的东西：npm 包、本地扩展目录、以及不支持的条目。
struct LocalEntries {
    npm: Vec<String>,
    dirs: Vec<LocalDir>,
    unsupported: Vec<String>,
    /// 自动发现但有意跳过的目录（例如带 node_modules 的平台相关扩展），
    /// 直接作为人类可读说明放进报告的 `skipped`。
    skipped_notes: Vec<String>,
}

struct LocalDir {
    /// 合并进远端 settings.json 的条目，形如 `extensions/pi-foo`。
    entry: String,
    /// 相对 `~/.pi/agent/extensions/` 的路径（可能含子目录）。
    rel: String,
    /// 本机真实目录。
    local: PathBuf,
    /// 本机目录带 node_modules：不能直接 scp（平台相关二进制/体积），改成
    /// 「上传源码（排除 node_modules）+ 远端用随包 npm 安装生产依赖」。
    needs_install: bool,
}

/// 收集本机 `settings.json` 的 `packages` 条目并分类。
fn collect_local_entries(settings: &Value) -> LocalEntries {
    let mut out = LocalEntries {
        npm: Vec::new(),
        dirs: Vec::new(),
        unsupported: Vec::new(),
        skipped_notes: Vec::new(),
    };
    let ext_root = pi_agent_dir().join("extensions");
    let packages = settings
        .get("packages")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut seen = HashSet::new();
    for entry in &packages {
        let Some(raw) = entry.as_str() else {
            out.unsupported
                .push(serde_json::to_string(entry).unwrap_or_default());
            continue;
        };
        let raw = raw.trim();
        if raw.is_empty() || !seen.insert(raw.to_string()) {
            continue;
        }
        let norm = normalize_source(raw);
        if norm.starts_with("npm:") {
            out.npm.push(raw.to_string());
            continue;
        }
        // 相对写法：`extensions/foo`。
        if let Some(rel) = norm.strip_prefix("extensions/") {
            let rel = rel.trim_matches('/').to_string();
            if rel.is_empty() {
                out.unsupported.push(raw.to_string());
                continue;
            }
            let local = ext_root.join(rel.replace('/', std::path::MAIN_SEPARATOR_STR));
            let needs_install = local.join("node_modules").is_dir();
            out.dirs.push(LocalDir {
                entry: format!("extensions/{rel}"),
                local,
                rel,
                needs_install,
            });
            continue;
        }
        // 绝对写法：必须落在本机 extensions 目录下，否则不碰。
        let p = PathBuf::from(raw);
        if p.is_absolute() {
            if let Ok(rel) = p.strip_prefix(&ext_root) {
                let rel = rel
                    .components()
                    .map(|c| c.as_os_str().to_string_lossy())
                    .collect::<Vec<_>>()
                    .join("/");
                if !rel.is_empty() {
                    let needs_install = p.join("node_modules").is_dir();
                    out.dirs.push(LocalDir {
                        entry: format!("extensions/{rel}"),
                        rel,
                        local: p,
                        needs_install,
                    });
                    continue;
                }
            }
        }
        out.unsupported.push(raw.to_string());
    }

    // settings.json 只登记了部分扩展；pi 还会**自动发现** `~/.pi/agent/extensions/`
    // 下所有带 `pi.extensions` / `index.ts|js` 的目录（见 pi 的
    // `collectAutoExtensionEntries`）。用户自己写、没登记进 `packages` 的包就在这里，
    // 之前完全不会镜像。带 node_modules 的目录也镜像：只传源码，依赖由远端随包
    // npm 重装（本机 300MB+ 的 node_modules 可能有平台相关二进制，不能直传）。
    let listed: HashSet<String> = out.dirs.iter().map(|d| d.rel.clone()).collect();
    let (auto_dirs, auto_skipped) = discover_auto_extension_dirs(&ext_root, &listed);
    out.dirs.extend(auto_dirs);
    out.skipped_notes.extend(auto_skipped);
    out
}

/// pi 是否会把 `dir` 当成一个扩展：`package.json` 的 `pi.extensions` 指向真实
/// 文件，或目录里有 `index.ts` / `index.js`。
fn is_pi_extension_dir(dir: &Path) -> bool {
    if let Ok(text) = std::fs::read_to_string(dir.join("package.json")) {
        if let Ok(doc) = serde_json::from_str::<Value>(&text) {
            if let Some(entries) = doc.pointer("/pi/extensions").and_then(Value::as_array) {
                if entries
                    .iter()
                    .filter_map(Value::as_str)
                    .any(|p| dir.join(p).exists())
                {
                    return true;
                }
            }
        }
    }
    dir.join("index.ts").is_file() || dir.join("index.js").is_file()
}

/// 扫描 `~/.pi/agent/extensions/` 顶层，补上 pi 会自动发现但没写进 `packages` 的目录。
fn discover_auto_extension_dirs(
    ext_root: &Path,
    already: &HashSet<String>,
) -> (Vec<LocalDir>, Vec<String>) {
    let mut dirs = Vec::new();
    let skipped = Vec::new();
    let Ok(read) = std::fs::read_dir(ext_root) else {
        return (dirs, skipped);
    };
    let mut entries: Vec<_> = read.flatten().collect();
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with('.') || already.contains(&name) {
            continue;
        }
        if !is_pi_extension_dir(&path) {
            continue;
        }
        let needs_install = path.join("node_modules").is_dir();
        dirs.push(LocalDir {
            entry: format!("extensions/{name}"),
            rel: name,
            local: path,
            needs_install,
        });
    }
    (dirs, skipped)
}

/// 远端 `settings.json` 里已登记的所有来源（字符串条目 + 对象条目的 `source`）。
fn package_sources(settings: &Value) -> Vec<String> {
    settings
        .get("packages")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|e| match e {
                    Value::String(s) => Some(s.clone()),
                    Value::Object(o) => o.get("source").and_then(Value::as_str).map(str::to_string),
                    _ => None,
                })
                .collect()
        })
        .unwrap_or_default()
}

/// 把本地目录扩展的条目合并进远端 settings 的 `packages`，返回新增的条目。
///
/// 纯函数（可单测）：远端已有的字符串条目与对象条目都不动，只追加缺失项。
fn merge_package_entries(mut doc: Value, entries: &[String]) -> (Value, Vec<String>) {
    if !doc.is_object() {
        return (doc, Vec::new());
    }
    let existing: HashSet<String> = package_sources(&doc)
        .iter()
        .map(|s| normalize_source(s))
        .collect();
    let mut added = Vec::new();
    for e in entries {
        if existing.contains(&normalize_source(e)) {
            continue;
        }
        match doc.get_mut("packages").and_then(Value::as_array_mut) {
            Some(arr) => arr.push(Value::String(e.clone())),
            None => doc["packages"] = json!([e.clone()]),
        }
        added.push(e.clone());
    }
    (doc, added)
}

/// 读远端 `~/.pi/agent/settings.json`，返回 (文档, 真实绝对路径)。
/// 文件不存在返回空对象（首次镜像的常态）。
fn read_remote_settings(
    home: &str,
    host: &str,
    port: u32,
    username: &str,
    auth: &SshAuth,
) -> Result<(Value, String), String> {
    let path = format!("{home}/.pi/agent/settings.json");
    let body = ssh_run(
        host,
        port,
        username,
        auth,
        &format!("cat {} 2>/dev/null || echo __HELIX_MISSING__", shell_quote(&path)),
        None,
    )?;
    if body.trim() == "__HELIX_MISSING__" || body.trim().is_empty() {
        return Ok((json!({}), path));
    }
    // 远端文件损坏时**不能**当成空文档继续写：那会把用户原有配置整体覆盖掉。
    let doc: Value = serde_json::from_str(&body)
        .map_err(|e| format!("远端 {path} 不是合法 JSON（{e}），未镜像任何扩展"))?;
    if !doc.is_object() {
        return Err(format!("远端 {path} 不是 JSON 对象，未镜像任何扩展"));
    }
    Ok((doc, path))
}

/// 把本机目录递归上传到远端某个已存在的父目录（保留目录名）。
fn scp_dir(
    local: &Path,
    remote_parent: &str,
    host: &str,
    port: u32,
    username: &str,
    auth: &SshAuth,
) -> Result<(), String> {
    let parent = local
        .parent()
        .ok_or_else(|| format!("无效的扩展路径: {}", local.display()))?;
    let name = local
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or_else(|| format!("无效的扩展目录名: {}", local.display()))?;
    let mut c = Command::new("scp");
    c.args(&ssh_opts_for(auth))
        .arg("-P")
        .arg(port.to_string())
        .arg("-r")
        .arg(name)
        .arg(format!("{username}@{host}:{remote_parent}"));
    c.current_dir(parent);
    apply_auth_env(&mut c, auth);
    detach_window(&mut c);
    let out = c
        .output()
        .map_err(|e| format!("执行 scp 失败: {e}"))?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
    }
    Ok(())
}

/// 上传一个扩展目录，但**排除 `node_modules`**：本机依赖里常有 Windows/darwin
/// 的原生二进制，直接 scp 到 Linux 既大又不可用。远端随后用随包 npm 重装生产依赖。
fn upload_dir_without_node_modules(
    local: &Path,
    remote_parent: &str,
    host: &str,
    port: u32,
    username: &str,
    auth: &SshAuth,
) -> Result<(), String> {
    let parent = local
        .parent()
        .ok_or_else(|| format!("无效的扩展路径: {}", local.display()))?;
    let name = local
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or_else(|| format!("无效的扩展目录名: {}", local.display()))?;
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let tmp = std::env::temp_dir().join(format!("helix-ext-{name}-{stamp}.tgz"));
    let out = Command::new("tar")
        .arg("-czf")
        .arg(&tmp)
        .arg("--exclude=node_modules")
        .arg("--exclude=.git")
        .arg("-C")
        .arg(parent)
        .arg(name)
        .output()
        .map_err(|e| format!("执行 tar 打包 {name} 失败: {e}"))?;
    if !out.status.success() {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!(
            "打包 {name} 失败: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    let bytes = std::fs::read(&tmp).map_err(|e| format!("读取打包文件失败: {e}"))?;
    let _ = std::fs::remove_file(&tmp);

    let remote_tmp = format!("{remote_parent}/.helix-{name}-{stamp}.tgz");
    ssh_run(
        host,
        port,
        username,
        auth,
        &format!("cat > {}", shell_quote(&remote_tmp)),
        Some(&bytes),
    )?;
    let cmd = format!(
        "set -e; mkdir -p {p}; tar -xzf {t} -C {p}; rm -f {t}",
        p = shell_quote(remote_parent),
        t = shell_quote(&remote_tmp),
    );
    ssh_run(host, port, username, auth, &cmd, None).map(|_| ())
}

/// 在远端扩展目录里用随包 node 自带的 npm 安装生产依赖。
///
/// 官方 Node 发行包自带 `lib/node_modules/npm`，所以远端不需要预装 npm。用
/// `--omit=dev`（只装运行时依赖）和 `--ignore-scripts`（避免在陌生机器上执行
/// postinstall / 依赖构建工具），装完由连接后的 pi 自检兜底。
fn install_remote_deps(
    remote_dir: &str,
    node: &str,
    host: &str,
    port: u32,
    username: &str,
    auth: &SshAuth,
) -> Result<(), String> {
    let node_dir = Path::new(node)
        .parent()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    let runtime_dir = Path::new(&node_dir)
        .parent()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    let npm_cli = format!("{runtime_dir}/lib/node_modules/npm/bin/npm-cli.js");
    // 与 jiti 下载同源：远端网络通常走镜像更稳；可用环境变量覆盖回官方源。
    let registry = std::env::var("HELIX_REMOTE_NPM_REGISTRY")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "https://registry.npmmirror.com".to_string());
    let args = format!(
        "install --omit=dev --no-audit --no-fund --ignore-scripts --registry={}",
        shell_quote(&registry)
    );
    let with_bundled = format!("{} {} {args}", shell_quote(node), shell_quote(&npm_cli));
    let with_path_npm = format!("npm {args}");
    // npm-cli.js 不存在（精简 node 包）时退回 PATH 里的 npm。
    let cmd = format!(
        "export PATH={nd}:$PATH; cd {d}; \
         if command -v timeout >/dev/null 2>&1; then \
           if [ -f {npm} ]; then timeout 600 {with_bundled}; else timeout 600 {with_path_npm}; fi; \
         else \
           if [ -f {npm} ]; then {with_bundled}; else {with_path_npm}; fi; \
         fi",
        nd = shell_quote(&node_dir),
        d = shell_quote(remote_dir),
        npm = shell_quote(&npm_cli),
    );
    ssh_run(host, port, username, auth, &cmd, None).map(|_| ())
}

/// 远端目录是否存在。
fn remote_dir_exists(
    remote: &str,
    host: &str,
    port: u32,
    username: &str,
    auth: &SshAuth,
) -> Result<bool, String> {
    let out = ssh_run(
        host,
        port,
        username,
        auth,
        &format!("test -d {} && echo __HELIX_EXISTS__ || true", shell_quote(remote)),
        None,
    )?;
    Ok(out.lines().any(|l| l.trim() == "__HELIX_EXISTS__"))
}

/// 在远端用随包 node + pi 安装一个 npm 扩展（`pi install` 会自己写 settings）。
fn install_remote_npm(
    entry: &str,
    node: &str,
    pi_cli: &str,
    host: &str,
    port: u32,
    username: &str,
    auth: &SshAuth,
) -> Result<(), String> {
    let node_dir = Path::new(node)
        .parent()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    // 远端可能没有外网 / npm 卡住：有 `timeout` 就套一层，别让一次连接无限等。
    // macOS 默认没有 timeout，检测不到时退回裸命令。
    let pi_install = format!(
        "{} {} install {}",
        shell_quote(node),
        shell_quote(pi_cli),
        shell_quote(entry),
    );
    let cmd = format!(
        "export PATH={}:$PATH; if command -v timeout >/dev/null 2>&1; then timeout 240 {pi_install}; else {pi_install}; fi",
        shell_quote(&node_dir),
    );
    ssh_run(host, port, username, auth, &cmd, None).map(|_| ())
}

/// 镜像入口：读本机 `packages` → 远端 settings 去重 → npm 安装 / 本地目录上传
/// → 把目录条目合并回远端 settings。
///
/// 失败绝不影响连接流程本身：调用方把它降级成 `extensionError` 即可。
#[allow(clippy::too_many_arguments)]
pub fn mirror_extensions_to_remote(
    home: &str,
    node: &str,
    pi_cli: &str,
    host: &str,
    port: u32,
    username: &str,
    auth: &SshAuth,
) -> Result<ExtensionReport, String> {
    let local = collect_local_entries(&read_pi_settings());
    let mut report = ExtensionReport {
        remote_path: format!("{home}/.pi/agent/settings.json"),
        ..Default::default()
    };
    report.skipped.extend(local.skipped_notes.iter().cloned());
    if local.npm.is_empty() && local.dirs.is_empty() && local.unsupported.is_empty() {
        return Ok(report);
    }
    report.failed.extend(
        local
            .unsupported
            .iter()
            .map(|e| format!("{e}: 仅支持 npm: 包与 extensions/ 目录")),
    );
    let (remote_doc, remote_path) = read_remote_settings(home, host, port, username, auth)?;
    report.remote_path = remote_path.clone();

    // 1) npm 包：远端 settings 里已有同名包（忽略版本号）就跳过。
    let existing_npm: HashSet<String> = package_sources(&remote_doc)
        .iter()
        .filter_map(|s| npm_key(s))
        .collect();
    for entry in &local.npm {
        let key = npm_key(entry).unwrap_or_else(|| entry.clone());
        if existing_npm.contains(&key) {
            report.skipped.push(entry.clone());
            continue;
        }
        match install_remote_npm(entry, node, pi_cli, host, port, username, auth) {
            Ok(()) => report.installed.push(entry.clone()),
            Err(e) => {
                // 错误里可能带 npm 输出，截断避免回给前端过长。
                let reason = e.chars().take(300).collect::<String>();
                report.failed.push(format!("{entry}: {reason}"));
            }
        }
    }

    // 2) 本地目录扩展：远端已有同名目录就跳过；否则上传并登记。
    //
    // npm 安装可能改写了远端 settings，所以目录合并前重新读一次。
    let agent_dir = format!("{home}/.pi/agent");
    let remote_ext = format!("{agent_dir}/extensions");
    let mut dir_entries: Vec<String> = Vec::new();
    for d in &local.dirs {
        if !d.local.is_dir() {
            report
                .failed
                .push(format!("{}: 本机目录不存在", d.entry));
            continue;
        }
        let remote_target = format!("{remote_ext}/{}", d.rel);
        if remote_dir_exists(&remote_target, host, port, username, auth)? {
            report.skipped.push(d.entry.clone());
            continue;
        }
        let remote_parent = remote_target
            .rsplit_once('/')
            .map(|(p, _)| p.to_string())
            .unwrap_or_else(|| remote_ext.clone());
        if let Err(e) = ssh_run(
            host,
            port,
            username,
            auth,
            &format!("mkdir -p {}", shell_quote(&remote_parent)),
            None,
        ) {
            report.failed.push(format!("{}: {e}", d.entry));
            continue;
        }
        let uploaded = if d.needs_install {
            upload_dir_without_node_modules(&d.local, &remote_parent, host, port, username, auth)
                .and_then(|_| {
                    install_remote_deps(&remote_target, node, host, port, username, auth)
                })
        } else {
            scp_dir(&d.local, &remote_parent, host, port, username, auth)
        };
        match uploaded {
            Ok(()) => {
                report.installed.push(d.entry.clone());
                dir_entries.push(d.entry.clone());
            }
            Err(e) => {
                // 上传/装依赖失败会留下「有源码没依赖」的半成品目录；pi 的自动
                // 发现只认目录里的入口文件，不会因为它没登记就忽略，于是每次
                // 启动都会加载失败。这里直接清掉，等下次连接重来。
                let _ = ssh_run(
                    host,
                    port,
                    username,
                    auth,
                    &format!("rm -rf {}", shell_quote(&remote_target)),
                    None,
                );
                report.failed.push(format!("{}: {e}", d.entry));
            }
        }
    }

    // 3) 把新上传目录的条目合并进远端 settings.json（保留远端其他一切）。
    if !dir_entries.is_empty() {
        let (fresh, _) = read_remote_settings(home, host, port, username, auth)?;
        let (merged, added) = merge_package_entries(fresh, &dir_entries);
        if !added.is_empty() {
            let body = serde_json::to_string_pretty(&merged)
                .map_err(|e| format!("序列化 settings.json 失败: {e}"))?;
            let cmd = format!(
                "mkdir -p {d} && cat > {p}.helix-tmp && mv {p}.helix-tmp {p}",
                d = shell_quote(&agent_dir),
                p = shell_quote(&remote_path),
            );
            ssh_run(host, port, username, auth, &cmd, Some(body.as_bytes()))?;
        }
    }

    report.installed.sort();
    report.skipped.sort();
    report.failed.sort();
    Ok(report)
}

/// 回滚本次连接新装的扩展：删掉远端目录、从远端 `settings.json` 的 `packages`
/// 里移除对应条目。用于「镜像后 pi 自检失败」时把远端恢复成可连接状态。
///
/// npm 包只移除登记、不删 `~/.pi/agent/npm/node_modules` 下的文件——文件可能被
/// 别的包复用，删了更难恢复。
pub fn rollback_extensions(
    home: &str,
    entries: &[String],
    host: &str,
    port: u32,
    username: &str,
    auth: &SshAuth,
) -> Result<(), String> {
    if entries.is_empty() {
        return Ok(());
    }
    let remove: HashSet<String> = entries.iter().map(|e| normalize_source(e)).collect();
    let remove_npm: HashSet<String> = entries.iter().filter_map(|e| npm_key(e)).collect();

    // 1) 删除本机目录扩展在远端的副本。
    for entry in entries {
        let norm = normalize_source(entry);
        let Some(rel) = norm.strip_prefix("extensions/") else {
            continue;
        };
        if rel.is_empty()
            || rel
                .split('/')
                .any(|c| c.is_empty() || c == "." || c == "..")
        {
            continue;
        }
        let path = format!("{home}/.pi/agent/extensions/{rel}");
        let _ = ssh_run(
            host,
            port,
            username,
            auth,
            &format!("rm -rf {}", shell_quote(&path)),
            None,
        );
    }

    // 2) 从远端 settings.json 里摘掉对应来源。
    let (mut doc, path) = read_remote_settings(home, host, port, username, auth)?;
    let Some(arr) = doc.get("packages").and_then(Value::as_array).cloned() else {
        return Ok(());
    };
    let matches = |source: &str| -> bool {
        let norm = normalize_source(source);
        if remove.contains(&norm) {
            return true;
        }
        npm_key(source)
            .map(|k| remove_npm.contains(&k))
            .unwrap_or(false)
    };
    let original_len = arr.len();
    let filtered: Vec<Value> = arr
        .into_iter()
        .filter(|v| match v {
            Value::String(s) => !matches(s),
            Value::Object(o) => !o
                .get("source")
                .and_then(Value::as_str)
                .map(matches)
                .unwrap_or(false),
            _ => true,
        })
        .collect();
    if filtered.len() == original_len {
        return Ok(());
    }
    doc["packages"] = Value::Array(filtered);
    let body = serde_json::to_string_pretty(&doc)
        .map_err(|e| format!("序列化 settings.json 失败: {e}"))?;
    let cmd = format!(
        "mkdir -p {d} && cat > {p}.helix-tmp && mv {p}.helix-tmp {p}",
        d = shell_quote(&format!("{home}/.pi/agent")),
        p = shell_quote(&path),
    );
    ssh_run(host, port, username, auth, &cmd, Some(body.as_bytes()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn npm_key_strips_versions_but_keeps_scope() {
        assert_eq!(npm_key("npm:@scope/pkg").as_deref(), Some("@scope/pkg"));
        assert_eq!(npm_key("npm:@scope/pkg@1.2.3").as_deref(), Some("@scope/pkg"));
        assert_eq!(npm_key("npm:plain@2.0.0").as_deref(), Some("plain"));
        assert_eq!(npm_key("extensions/foo"), None);
    }

    #[test]
    fn merge_appends_missing_and_keeps_existing() {
        let remote = json!({
            "packages": [
                "extensions/already",
                { "source": "npm:x", "disabled": true }
            ],
            "other": 1
        });
        let (doc, added) = merge_package_entries(
            remote,
            &[
                "extensions/already".to_string(),
                "extensions/new".to_string(),
            ],
        );
        assert_eq!(added, vec!["extensions/new"]);
        assert_eq!(doc.pointer("/other").unwrap(), &json!(1));
        assert!(doc
            .pointer("/packages/1/disabled")
            .and_then(Value::as_bool)
            .unwrap_or(false));
        assert!(doc
            .pointer("/packages/2")
            .and_then(Value::as_str)
            .map(|s| s == "extensions/new")
            .unwrap_or(false));
    }

    #[test]
    fn merge_creates_packages_array_when_absent() {
        let (doc, added) = merge_package_entries(json!({}), &["extensions/a".to_string()]);
        assert_eq!(added, vec!["extensions/a"]);
        assert_eq!(doc.pointer("/packages/0").unwrap(), "extensions/a");
    }

    #[test]
    fn discovers_auto_extension_dirs_and_marks_node_modules() {
        let root = std::env::temp_dir().join(format!("helix-ext-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("self-written")).unwrap();
        std::fs::write(root.join("self-written/index.ts"), "export default () => {}\n").unwrap();
        std::fs::create_dir_all(root.join("with-deps").join("node_modules")).unwrap();
        std::fs::write(root.join("with-deps/index.ts"), "x\n").unwrap();
        std::fs::create_dir_all(root.join("not-an-ext")).unwrap();

        let (dirs, _skipped) = discover_auto_extension_dirs(&root, &HashSet::new());
        assert_eq!(dirs.len(), 2);
        let plain = dirs.iter().find(|d| d.rel == "self-written").unwrap();
        assert!(!plain.needs_install);
        let deps = dirs.iter().find(|d| d.rel == "with-deps").unwrap();
        assert!(deps.needs_install);
        let _ = std::fs::remove_dir_all(&root);
    }
}
