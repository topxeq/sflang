// sf --update：自更新到 magicdo.top 上的最新版本。
//
// 流程（对标 xxssh 的 self-update）：
//   1. GET https://magicdo.top/api/products?id=sf 取版本清单（含各平台 sha256）。
//   2. 按 当前 OS/arch 精确匹配平台条目，取 isLatest 中最高版本。
//   3. 与当前版本比较，相同则"已是最新"。
//   4. 下载到 <exe>.new（流式落盘 + 进度显示，不占大块内存）。
//   5. sha256 校验，不匹配即删除并退出（绝不动现有安装）。
//   6. 换装：<exe> → <exe>.old、<exe>.new → <exe>（Windows 允许重命名运行中的
//      自身，实现安全替换）；失败回滚恢复原文件。
//   7. 延迟清理 <exe>.old（分离进程，等本进程退出后删）。
//
// 复用 sflang 库现成能力（不引入新依赖）：http_lite（ureq+rustls 客户端、
// 流式落盘）、hash::sha256、builtins_json::parse_json_str。

use std::io::Write as _;
use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, Instant};

use sflang::builtins_json::parse_json_str;
use sflang::hash::sha256;
use sflang::http_lite::{http_request, BodyReadOpts};
use sflang::value::Value;

/// magicdo.top API 基地址。
const BASE: &str = "https://magicdo.top";
/// 本产品在仙缘渡的产品 id。
const PRODUCT_ID: &str = "sf";
/// 下载体大小上限（字节）：二进制约 20-40MB，200MB 余量足够，防异常响应撑爆内存/磁盘。
const MAX_DOWNLOAD_BYTES: u64 = 200 * 1024 * 1024;

/// VersionEntry 版本清单中的一个平台条目（从产品 API JSON 提取）。
#[derive(Debug, Clone)]
struct VersionEntry {
    /// platform 平台名（如 "Windows"、"Linux x64"、"Linux ARM64"、"macOS"）。
    platform: String,
    /// arch 架构（"x64"/"amd64"/"arm64"/"universal"，可能为空=通用）。
    arch: String,
    /// version 版本号（如 "0.2.6"）。
    version: String,
    /// file 下载路径（相对 BASE，如 "/downloads/sf/sf.exe"）。
    file: String,
    /// sha256 期望摘要（十六进制小写；可能为空=不做校验）。
    sha256: String,
    /// is_latest 是否标记为最新版本。
    is_latest: bool,
}

/// run 执行自更新主流程。返回进程退出码（0=成功或已是最新，1=失败）。
pub fn run() -> std::process::ExitCode {
    let current = env!("CARGO_PKG_VERSION");
    println!("🔍 当前版本: v{}", current);

    // 1. 拉取产品版本清单
    let entries = match fetch_versions() {
        Ok(v) => v,
        Err(e) => {
            eprintln!("❌ 获取最新版本信息失败: {}", e);
            eprintln!("可能原因：网络不通；代理未配置；magicdo.top 服务不可用");
            print_manual_update();
            return std::process::ExitCode::from(1);
        }
    };

    // 2. 当前平台的精确匹配
    let (want_platform, want_arch) = match current_platform() {
        Some(p) => p,
        None => {
            eprintln!("❌ 当前操作系统不受支持，无法自更新");
            print_manual_update();
            return std::process::ExitCode::from(1);
        }
    };
    let mine = matching_entries(&entries, want_platform, want_arch);
    let latest = match highest_version(&mine) {
        Some(v) => v,
        None => {
            eprintln!("❌ 服务端没有当前平台（{}/{}）的最新版本条目", want_platform, want_arch);
            eprintln!("服务端现有平台: {}", list_platforms(&entries));
            print_manual_update();
            return std::process::ExitCode::from(1);
        }
    };
    println!("📦 最新版本: v{}", latest);

    // 3. 版本比较：仅当线上版本**严格更高**才更新。
    //    相同 → 已是最新；本地更新（开发机构建领先于已发布版）→ 绝不降级
    //    （此前只判相等，本地 0.2.7 会被线上 0.2.6"更新"覆盖，实测踩中）。
    match compare_version(latest.as_str(), current) {
        0 => {
            println!("✅ 已是最新，无需更新。");
            return std::process::ExitCode::SUCCESS;
        }
        x if x < 0 => {
            println!(
                "✅ 当前版本 v{} 比线上最新版 v{} 还新（可能是本地构建），跳过更新。",
                current, latest
            );
            return std::process::ExitCode::SUCCESS;
        }
        _ => {}
    }

    // 4. 取目标条目（最新版本中属于当前平台的那条）
    let target = match mine.iter().find(|v| v.version == latest) {
        Some(t) => t.clone(),
        None => {
            eprintln!("❌ v{} 下没有当前平台（{}/{}）的条目", latest, want_platform, want_arch);
            return std::process::ExitCode::from(1);
        }
    };

    println!("⬆️  正在更新 v{} -> v{} ...", current, latest);

    // 5. 定位自身可执行文件
    let exe_path = match current_exe() {
        Ok(p) => p,
        Err(e) => {
            eprintln!("❌ 无法确定自身可执行文件路径: {}", e);
            eprintln!("可能原因：运行环境异常（current_exe 失败极少见，可重试）");
            return std::process::ExitCode::from(1);
        }
    };

    // 6. 下载到 <exe>.new
    let new_path = exe_for_suffix(&exe_path, "new");
    println!("📥 下载 {}", target.file);
    if let Err(e) = download(&target.file, &new_path) {
        eprintln!("❌ 下载失败: {}", e);
        eprintln!("可能原因：网络中断/代理问题；服务端文件缺失；磁盘空间不足");
        eprintln!("说明：现有安装未被改动，可放心重试");
        let _ = std::fs::remove_file(&new_path);
        print_manual_update();
        return std::process::ExitCode::from(1);
    }

    // 7. sha256 校验（在临时文件上做，校验不过绝不触碰现有安装）
    if !target.sha256.is_empty() {
        match sha256_file(&new_path) {
            Ok(actual) => {
                if !actual.eq_ignore_ascii_case(&target.sha256) {
                    eprintln!("❌ sha256 不匹配:");
                    eprintln!("   期望: {}", target.sha256);
                    eprintln!("   实际: {}", actual);
                    eprintln!("说明：文件可能被网络截断或被篡改，已丢弃下载文件，现有安装未被改动");
                    let _ = std::fs::remove_file(&new_path);
                    return std::process::ExitCode::from(1);
                }
                println!("✅ sha256 校验通过");
            }
            Err(e) => {
                eprintln!("❌ 计算 sha256 失败: {}", e);
                let _ = std::fs::remove_file(&new_path);
                return std::process::ExitCode::from(1);
            }
        }
    }

    // 8. 换装（失败自动回滚）
    if let Err(e) = replace_exe(&exe_path, &new_path) {
        eprintln!("❌ 换装失败: {}", e);
        eprintln!("可能原因：目标目录无写权限（如 /usr/local/bin 需要 sudo）；文件被占用");
        return std::process::ExitCode::from(1);
    }

    // 9. Unix 上确保可执行位
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Err(e) = std::fs::set_permissions(&exe_path, std::fs::Permissions::from_mode(0o755)) {
            eprintln!("⚠️ chmod 失败: {}（文件可能不可执行）", e);
        }
    }

    // 10. 延迟清理 .old 备份（分离进程，等本进程退出后再删）
    let old_path = exe_for_suffix(&exe_path, "old");
    if old_path.exists() {
        schedule_cleanup(&old_path);
    }

    println!();
    println!("✅ 已更新到 v{}: {}", latest, exe_path.display());
    println!("💡 重新运行 sf 即使用新版本（运行中的会话不受影响）。");
    std::process::ExitCode::SUCCESS
}

/// fetch_versions 拉取产品 API 并解析出版本条目列表。
fn fetch_versions() -> Result<Vec<VersionEntry>, String> {
    let url = format!("{}/api/products?id={}", BASE, PRODUCT_ID);
    let resp = http_request("GET", &url, &[], "", &[], 30, 0, None, false, &mut BodyReadOpts::default())?;
    if resp.status != 200 {
        return Err(format!("HTTP 状态码 {}（期望 200）", resp.status));
    }
    let text = String::from_utf8_lossy(&resp.body).to_string();
    let root = parse_json_str(&text).map_err(|e| format!("解析 JSON 失败: {}", e))?;

    // 公共 API 响应可能是顶层扁平产品对象，也可能包在 product/data 字段下，三者兜底
    let product = field_value(&root, &["product", "data"]).unwrap_or(root);
    let versions = field_value(&product, &["versions"])
        .ok_or_else(|| "响应中没有 versions 字段".to_string())?;

    let list = match &versions {
        Value::Array(arr) => arr.lock().map_err(|_| "versions 数组锁失败")?.clone(),
        _ => return Err("versions 不是数组".to_string()),
    };

    let mut out = Vec::new();
    for item in list {
        if !matches!(item, Value::Map(_)) {
            continue; // 非对象条目跳过，防御异常响应
        }
        out.push(parse_entry(&item));
    }
    Ok(out)
}

/// field_value 依次尝试若干字段名，返回第一个存在且非 Undefined 的值。
/// 注意：parse_json_str 产出的 JSON 对象是 Value::Map（OrdMap），不是 Value::Object。
fn field_value(v: &Value, names: &[&str]) -> Option<Value> {
    if let Value::Map(m) = v {
        let map = m.lock().ok()?;
        for n in names {
            match map.get(n) {
                Some(x) if !matches!(x, Value::Undefined) => return Some(x),
                _ => continue,
            }
        }
    }
    None
}

/// parse_entry 把单个 JSON 对象条目转成 VersionEntry（缺字段给安全默认值）。
fn parse_entry(v: &Value) -> VersionEntry {
    let get_str = |k: &str| -> String {
        match field_value(v, &[k]) {
            Some(Value::Str(s)) => s.to_string(),
            _ => String::new(),
        }
    };
    let is_latest = matches!(field_value(v, &["isLatest"]), Some(Value::Bool(true)));
    VersionEntry {
        platform: get_str("platform"),
        arch: get_str("arch"),
        version: get_str("version"),
        file: get_str("file"),
        sha256: get_str("sha256"),
        is_latest,
    }
}

/// current_platform 返回当前运行平台的（platform, arch）精确匹配键。
fn current_platform() -> Option<(&'static str, &'static str)> {
    if cfg!(target_os = "windows") {
        Some(("Windows", "x64"))
    } else if cfg!(target_os = "linux") {
        match std::env::consts::ARCH {
            "aarch64" => Some(("Linux ARM64", "arm64")),
            _ => Some(("Linux x64", "amd64")),
        }
    } else if cfg!(target_os = "macos") {
        Some(("macOS", "universal"))
    } else {
        None
    }
}

/// matching_entries 过滤出当前平台（平台名精确匹配、arch 相同或条目为空=通用）
/// 且标记 isLatest 的条目。与安装器一样用精确匹配，避免子串误匹。
fn matching_entries(entries: &[VersionEntry], want_platform: &str, want_arch: &str) -> Vec<VersionEntry> {
    entries
        .iter()
        .filter(|v| {
            if !v.is_latest {
                return false;
            }
            if !v.platform.eq_ignore_ascii_case(want_platform) {
                return false;
            }
            v.arch.is_empty() || v.arch.eq_ignore_ascii_case(want_arch)
        })
        .cloned()
        .collect()
}

/// highest_version 返回条目列表中最高的版本号（列表为空返回 None）。
fn highest_version(entries: &[VersionEntry]) -> Option<String> {
    let mut best: Option<&str> = None;
    for v in entries {
        match best {
            None => best = Some(v.version.as_str()),
            Some(b) if compare_version(&v.version, b) > 0 => best = Some(v.version.as_str()),
            _ => {}
        }
    }
    best.map(|s| s.to_string())
}

/// list_platforms 列出全部 "platform/arch"（用于错误信息，帮助 AI/用户判断服务端状态）。
fn list_platforms(entries: &[VersionEntry]) -> String {
    entries
        .iter()
        .map(|v| format!("{}/{}", v.platform, if v.arch.is_empty() { "-" } else { v.arch.as_str() }))
        .collect::<Vec<_>>()
        .join(", ")
}

/// compare_version 比较两个点分版本号：>0 表示 a 更新，<0 表示 b 更新，0 表示相等。
/// 非数字前缀按 0 处理（如 "0.2.6-beta" 的第三段取 6）。
fn compare_version(a: &str, b: &str) -> i64 {
    let pa = parse_version_parts(a);
    let pb = parse_version_parts(b);
    let n = pa.len().max(pb.len());
    for i in 0..n {
        let x = pa.get(i).copied().unwrap_or(0);
        let y = pb.get(i).copied().unwrap_or(0);
        if x != y {
            return x as i64 - y as i64;
        }
    }
    0
}

/// parse_version_parts 把 "1.2.3" 拆成数字段（非数字字符截断该段）。
fn parse_version_parts(v: &str) -> Vec<u32> {
    v.split('.')
        .map(|seg| {
            let mut n = 0u32;
            for ch in seg.chars() {
                match ch.to_digit(10) {
                    Some(d) => n = n * 10 + d,
                    None => break,
                }
            }
            n
        })
        .collect()
}

/// current_exe 取自身可执行文件路径（去掉 Windows 扩展长度前缀 \\?\，显示更友好）。
fn current_exe() -> Result<PathBuf, std::io::Error> {
    let p = std::env::current_exe()?;
    let cleaned = p.to_string_lossy().to_string();
    let stripped = cleaned.strip_prefix(r"\\?\").unwrap_or(&cleaned);
    Ok(PathBuf::from(stripped))
}

/// exe_for_suffix 构造同目录、扩展名前加后缀的兄弟路径（如 sf.exe → sf.exe.new）。
fn exe_for_suffix(exe: &PathBuf, suffix: &str) -> PathBuf {
    let mut name = exe.file_name().map(|s| s.to_os_string()).unwrap_or_default();
    name.push(format!(".{}", suffix));
    exe.with_file_name(name)
}

/// download 下载文件到本地（流式落盘 + 进度显示）。
/// url 为相对路径时自动拼 BASE；用 http_lite 的流式 BodyReadOpts，不占大块内存。
fn download(url: &str, dest: &PathBuf) -> Result<(), String> {
    let full = if url.starts_with("http") {
        url.to_string()
    } else {
        format!("{}{}", BASE, url)
    };
    let sink = dest.clone();
    let started = Instant::now();
    let mut last_print = Instant::now();
    let mut progress = |received: u64, total: i64| {
        // 节流：每 400ms 或收尾时刷新一次进度行
        if last_print.elapsed() >= Duration::from_millis(400) || (total > 0 && received as i64 >= total) {
            last_print = Instant::now();
            if total > 0 {
                print!(
                    "\r📥 {:>6.1} / {:.1} MB ({:>3.0}%)",
                    received as f64 / 1048576.0,
                    total as f64 / 1048576.0,
                    received as f64 / total as f64 * 100.0
                );
            } else {
                print!("\r📥 {:>6.1} MB", received as f64 / 1048576.0);
            }
            let _ = std::io::stdout().flush();
            let _ = started; // 保留计时起点，便于将来输出速率
        }
    };
    let resp = http_request(
        "GET",
        &full,
        &[],
        "",
        &[],
        300,
        0,
        None,
        false,
        &mut BodyReadOpts {
            sink_path: Some(sink.as_path()),
            max_size: Some(MAX_DOWNLOAD_BYTES),
            progress: Some(&mut progress),
        },
    )?;
    if resp.status != 200 {
        return Err(format!("HTTP 状态码 {}（期望 200）", resp.status));
    }
    // 流式落盘模式下 body 为空、字节数在 body_len；确保进度行收尾干净
    println!("\r📥 {:>6.1} MB 下载完成        ", resp.body_len as f64 / 1048576.0);
    if resp.body_len == 0 {
        return Err("下载内容为空（0 字节）".to_string());
    }
    Ok(())
}

/// sha256_file 计算文件 sha256 十六进制摘要（复用 sflang::hash::sha256）。
fn sha256_file(path: &PathBuf) -> Result<String, String> {
    let data = std::fs::read(path).map_err(|e| format!("读取文件失败: {}（路径 {}）", e, path.display()))?;
    let digest = sha256(&data);
    Ok(digest.iter().map(|b| format!("{:02x}", b)).collect())
}

/// replace_exe 换装：exe → exe.old、exe.new → exe；第二步失败自动回滚。
/// Windows 允许重命名正在运行的自身，因此即便 sf 正在运行也能替换。
fn replace_exe(exe: &PathBuf, new_file: &PathBuf) -> Result<(), String> {
    let old_path = exe_for_suffix(exe, "old");
    let _ = std::fs::remove_file(&old_path); // 清掉历史残留
    std::fs::rename(exe, &old_path).map_err(|e| {
        format!("重命名当前 exe 失败: {}（可能原因：目录无写权限）", e)
    })?;
    if let Err(e) = std::fs::rename(new_file, exe) {
        // 回滚：尽力恢复原文件
        match std::fs::rename(&old_path, exe) {
            Ok(_) => return Err(format!("安装新 exe 失败: {}（已回滚，原版本完好）", e)),
            Err(rerr) => {
                return Err(format!(
                    "安装新 exe 失败: {}；回滚也失败: {}；原文件备份在 {}",
                    e,
                    rerr,
                    old_path.display()
                ));
            }
        }
    }
    Ok(())
}

/// schedule_cleanup 启动分离进程延迟删除旧备份（等当前进程退出后 .old 才可删）。
fn schedule_cleanup(old_path: &PathBuf) {
    let p = old_path.to_string_lossy().to_string();
    // Windows：ping -n 3 ≈ 等待 2 秒后删除（cmd 无 sleep）。
    // 必须用 raw_arg 原样传整条命令：普通 arg() 会按 MSVCRT 规则把内层引号
    // 转义成 \"，而 cmd 不认该转义，del 会收到残缺路径报"卷标语法不正确"。
    #[cfg(windows)]
    let spawn_result = {
        use std::os::windows::process::CommandExt;
        let mut c = Command::new("cmd");
        c.arg("/c").raw_arg(format!("ping 127.0.0.1 -n 3 > nul & del \"{}\"", p));
        c.spawn()
    };
    // Unix：进程退出即解锁，sleep 后直接删
    #[cfg(unix)]
    let spawn_result = {
        let mut c = Command::new("sh");
        c.args(["-c", &format!("sleep 3 && rm -f '{}'", p)]);
        c.spawn()
    };
    // 分离：不继承 stdio、不等待；失败不致命（启动清扫会兜底删除残留 .old）
    if let Ok(mut child) = spawn_result {
        let _ = child.stdin.take();
        let _ = child.stdout.take();
        let _ = child.stderr.take();
    }
}

/// cleanup_stale_backup 启动时清扫上一次更新遗留的 <exe>.old 备份。
/// 分离清理进程偶发失败（引号/环境问题）时的兜底；此时新 exe 已在位，删 .old 无风险。
pub fn cleanup_stale_backup() {
    if let Ok(exe) = current_exe() {
        let old = exe_for_suffix(&exe, "old");
        if old.exists() {
            let _ = std::fs::remove_file(&old); // 删不掉就留给下次，静默不扰
        }
    }
}

/// print_manual_update 打印各平台手动更新指引（自动更新失败时的兜底路径）。
fn print_manual_update() {
    if cfg!(windows) {
        eprintln!("   PowerShell:");
        eprintln!("     irm https://magicdo.top/install/sf.ps1 | iex");
    } else {
        eprintln!("   curl -fsSL https://magicdo.top/install/sf.sh | bash");
    }
    eprintln!("   或到 https://github.com/topxeq/sflang/releases 下载对应平台二进制。");
}

// ---- 单元测试：纯逻辑部分（版本比较/平台匹配/路径构造/换装）----

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(platform: &str, arch: &str, version: &str, is_latest: bool) -> VersionEntry {
        VersionEntry {
            platform: platform.to_string(),
            arch: arch.to_string(),
            version: version.to_string(),
            file: format!("/downloads/sf/test-{}.bin", version),
            sha256: String::new(),
            is_latest,
        }
    }

    #[test]
    fn test_compare_version() {
        assert_eq!(compare_version("0.2.6", "0.2.6"), 0);
        assert!(compare_version("0.2.7", "0.2.6") > 0);
        assert!(compare_version("0.2.10", "0.2.9") > 0); // 数字比较而非字典序
        assert!(compare_version("1.0.0", "0.9.9") > 0);
        assert!(compare_version("0.2", "0.2.0") == 0); // 缺段按 0
        assert!(compare_version("0.2.6-beta", "0.2.6") == 0); // 非数字后缀截断
    }

    #[test]
    fn test_update_decision_never_downgrades() {
        // 更新决策语义：仅当线上版本严格更新（compare > 0）才执行更新。
        // 相等 → 跳过；本地更新（开发机构建领先于已发布版）→ 跳过，绝不降级。
        // （实测教训：旧逻辑只判相等，本地 0.2.7 曾被线上 0.2.6 “更新”覆盖换装。）
        assert!(compare_version("0.2.6", "0.2.7") < 0, "线上更旧 → 必须跳过（不降级）");
        assert!(compare_version("0.2.6", "0.2.6") == 0, "相等 → 跳过");
        assert!(compare_version("0.2.7", "0.2.6") > 0, "线上严格更新 → 允许更新");
        assert!(compare_version("0.3.0", "0.2.9") > 0, "跨段比较正常");
    }

    #[test]
    fn test_matching_entries_exact_platform() {
        let entries = vec![
            entry("Windows", "x64", "0.2.6", true),
            entry("Windows GUI", "x64", "9.9.9", true), // 子串包含但平台名不同，不得误匹
            entry("Linux x64", "amd64", "0.2.6", true),
            entry("Linux ARM64", "arm64", "0.2.6", true),
            entry("macOS", "universal", "0.2.6", true),
            entry("Windows", "x64", "0.2.5", false), // 非 isLatest 不得入选
        ];
        let win = matching_entries(&entries, "Windows", "x64");
        assert_eq!(win.len(), 1);
        assert_eq!(win[0].version, "0.2.6");
        let arm = matching_entries(&entries, "Linux ARM64", "arm64");
        assert_eq!(arm.len(), 1);
        assert_eq!(arm[0].platform, "Linux ARM64");
    }

    #[test]
    fn test_highest_version_and_empty_arch() {
        let entries = vec![
            entry("Windows", "", "0.2.5", true),  // 空 arch 视为通用
            entry("Windows", "x64", "0.2.7", true),
        ];
        let win = matching_entries(&entries, "Windows", "x64");
        assert_eq!(highest_version(&win).unwrap(), "0.2.7");
        assert_eq!(highest_version(&[]), None);
    }

    #[test]
    fn test_exe_for_suffix() {
        let exe = PathBuf::from("/usr/local/bin/sf");
        assert_eq!(exe_for_suffix(&exe, "new"), PathBuf::from("/usr/local/bin/sf.new"));
        let exe = PathBuf::from("C:\\bin\\sf.exe");
        assert_eq!(exe_for_suffix(&exe, "old"), PathBuf::from("C:\\bin\\sf.exe.old"));
    }

    #[test]
    fn test_replace_exe_roundtrip_and_rollback() {
        // 临时目录里模拟换装：正常路径 + 第二步被占用（用目录顶替目标）触发回滚
        let dir = std::env::temp_dir().join(format!("sf_update_test_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("sf");
        let old = exe_for_suffix(&exe, "old");

        // 正常换装
        std::fs::write(&exe, b"v1").unwrap();
        let new_file = dir.join("sf.new");
        std::fs::write(&new_file, b"v2").unwrap();
        replace_exe(&exe, &new_file).unwrap();
        assert_eq!(std::fs::read(&exe).unwrap(), b"v2");
        assert_eq!(std::fs::read(&old).unwrap(), b"v1");

        // 回滚路径：第一步换装已把 sf.new 消费掉（不存在），第二步 rename 必败，
        // 应自动回滚且原文件完好
        std::fs::write(&exe, b"vX").unwrap();
        assert!(!new_file.exists(), "换装成功后 sf.new 应已被消费");
        let r = replace_exe(&exe, &new_file);
        assert!(r.is_err());
        assert_eq!(std::fs::read(&exe).unwrap(), b"vX", "回滚后原文件应完好无损");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
