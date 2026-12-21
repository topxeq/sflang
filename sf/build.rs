// build.rs — 纯标准库实现的 Windows 图标资源嵌入（零第三方依赖）。
//
// 原理：Windows exe 的图标是 PE 的 Win32 资源（RT_ICON + RT_GROUP_ICON），
// 由 MSVC 链接器（cvtres）从 .res 文件并入。本脚本按 .RES 二进制格式手写字节流：
//   .RES 文件 = 文件级哨兵头 + 若干资源条目（每条 = 32 字节 RESOURCEHEADER + 数据，按 4 字节对齐）
//   RESOURCEHEADER = DataSize u32, HeaderSize u32, Type(0xFFFF+序号), Name(0xFFFF+序号),
//                    DataVersion u32, MemoryFlags u16, LanguageId u16, Version u32, Characteristics u32
//   RT_ICON(3) 数据 = 图像本体（Vista+ 支持直接放 PNG）
//   RT_GROUP_ICON(14) 数据 = GRPICONDIR(6B) + GRPICONENTRY×N(14B，含资源 ID 而非文件偏移)
//
// 嵌入 16/32/48/256 四档尺寸（sf-icon-{16,32,48}.png + sf-icon.png 单一出处），
// Windows 按显示场景就近取用（任务栏 24px 取 32 档），避免 256 硬缩发糊。
// 布局已对照 windres -O res 实测产物逐字节核过（尤其文件哨兵不是 32 个零字节，
// 必须是 DataSize=0 的完整空 RESOURCEHEADER，否则 cvtres 报"文件已损坏"）。
//
// 生效范围：仅 windows+msvc 目标（.res 只有 MSVC 链接器认识）；Linux/macOS/-gnu
// 构建直接返回不受影响。素材缺失只告警不失败（256 主档必须存在，小档可选降级）。
//
// 附带收益：sf --build 生成的自包含 exe 是本程序的副本嵌脚本，图标自动继承。

use std::env;
use std::fs;
use std::path::PathBuf;

fn main() {
    // 目标门控：仅 Windows + MSVC 工具链嵌入资源
    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let target_env = env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    if target_os != "windows" || target_env != "msvc" {
        return;
    }

    // 图标源：仓库根目录的 sf-icon*.png / sf-icon-*.bin（与官网/仙缘渡同源，单一出处）。
    // 16/32/48 三档为 BMP 格式条目（.bin = BITMAPINFOHEADER+BGRA+AND 掩码）——LoadImageW
    // 不认 PNG 压缩条目（实测报 1813），标题栏 WM_SETICON 依赖 LoadImageW，小档必须 BMP；
    // 256 主档保留 PNG（shell/Explorer 走另一套路径支持 PNG，大视图质量更好）。
    // 小档缺失可降级（只嵌入存在的档位），256 主档缺失则跳过整个图标。
    let manifest = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap_or_default());
    let mut sizes: Vec<(u16, Vec<u8>)> = Vec::new();
    for (size, file) in [
        (16u16, "sf-icon-16.bin"),
        (32, "sf-icon-32.bin"),
        (48, "sf-icon-48.bin"),
        (256, "sf-icon.png"),
    ] {
        let path = manifest.join(format!("../{}", file));
        match fs::read(&path) {
            Ok(b) => sizes.push((size, b)),
            Err(e) if size == 256 => {
                // 主档缺失：跳过整个图标（只告警不失败）
                println!(
                    "cargo:warning=icon resource skipped: cannot read {}: {}",
                    path.display(),
                    e
                );
                return;
            }
            Err(_) => {
                // 小档缺失：告警并继续（少一档尺寸）
                println!("cargo:warning=icon size {} missing: {}", size, file);
            }
        }
    }

    let res = build_icon_res(&sizes);
    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap_or_default());
    let res_path = out_dir.join("icon.res");
    fs::write(&res_path, &res).expect("write icon.res");
    println!("cargo:rustc-link-arg-bins={}", res_path.display());

    // 图标或本脚本变更时才重跑
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed={}", manifest.join("../sf-icon.png").display());
    println!("cargo:rerun-if-changed={}", manifest.join("../sf-icon-16.bin").display());
    println!("cargo:rerun-if-changed={}", manifest.join("../sf-icon-32.bin").display());
    println!("cargo:rerun-if-changed={}", manifest.join("../sf-icon-48.bin").display());
}

/// write_u16/write_u32 按小端写入字节缓冲。
fn write_u16(buf: &mut Vec<u8>, v: u16) {
    buf.extend_from_slice(&v.to_le_bytes());
}
fn write_u32(buf: &mut Vec<u8>, v: u32) {
    buf.extend_from_slice(&v.to_le_bytes());
}

/// pad4 把缓冲补齐到 4 字节边界（.RES 格式要求条目按 DWORD 对齐）。
fn pad4(buf: &mut Vec<u8>) {
    while buf.len() % 4 != 0 {
        buf.push(0);
    }
}

/// push_entry 追加一个资源条目：序号型 Type/Name（无字符串表，HeaderSize 恒 32）。
fn push_entry(buf: &mut Vec<u8>, type_id: u16, name_id: u16, data: &[u8]) {
    pad4(buf);
    write_u32(buf, data.len() as u32); // DataSize
    write_u32(buf, 32);                // HeaderSize（序号型无字符串，头部恒 32 字节）
    write_u16(buf, 0xFFFF);            // Type: 序号标志
    write_u16(buf, type_id);
    write_u16(buf, 0xFFFF);            // Name: 序号标志
    write_u16(buf, name_id);
    write_u32(buf, 0);                 // DataVersion
    write_u16(buf, 0x1010);            // MemoryFlags: MOVEABLE | DISCARDABLE（windres 实测值）
    write_u16(buf, 0x0409);            // LanguageId: en-US
    write_u32(buf, 0);                 // Version
    write_u32(buf, 0);                 // Characteristics
    buf.extend_from_slice(data);
}

/// build_icon_res 由多档尺寸 PNG 生成完整 .RES 字节流。
/// RT_ICON 资源 ID 依次为 1..N（与 GRPICONENTRY.resourceID 一一对应）。
fn build_icon_res(sizes: &[(u16, Vec<u8>)]) -> Vec<u8> {
    let mut res = Vec::new();

    // 文件级哨兵头：DataSize=0 的完整空 RESOURCEHEADER（HeaderSize=32、Type/Name 序号 0、
    // 其余全零）——不能写成 32 个零字节，否则 cvtres 报"文件已损坏"
    write_u32(&mut res, 0);      // DataSize
    write_u32(&mut res, 32);     // HeaderSize
    write_u16(&mut res, 0xFFFF); // Type: 序号标志
    write_u16(&mut res, 0);
    write_u16(&mut res, 0xFFFF); // Name: 序号标志
    write_u16(&mut res, 0);
    write_u32(&mut res, 0);      // DataVersion
    write_u16(&mut res, 0);      // MemoryFlags
    write_u16(&mut res, 0);      // LanguageId
    write_u32(&mut res, 0);      // Version
    write_u32(&mut res, 0);      // Characteristics

    // RT_ICON(3) ID=1..N：各档 PNG 图像本体（升序 16/32/48/256）
    for (i, (_, png)) in sizes.iter().enumerate() {
        push_entry(&mut res, 3, (i + 1) as u16, png);
    }

    // RT_GROUP_ICON(14) ID=1：GRPICONDIR + GRPICONENTRY×N（指向各 RT_ICON）
    let mut grp = Vec::new();
    write_u16(&mut grp, 0);           // reserved
    write_u16(&mut grp, 1);           // type: icon
    write_u16(&mut grp, sizes.len() as u16); // count
    for (i, (size, png)) in sizes.iter().enumerate() {
        grp.push(if *size == 256 { 0 } else { *size as u8 }); // width: 256 用 0 表示
        grp.push(if *size == 256 { 0 } else { *size as u8 }); // height: 256 用 0 表示
        grp.push(0);                // colorcount
        grp.push(0);                // reserved
        write_u16(&mut grp, 1);     // planes
        write_u16(&mut grp, 32);    // bitcount
        write_u32(&mut grp, png.len() as u32); // bytesInRes
        write_u16(&mut grp, (i + 1) as u16);   // 资源 ID → 对应 RT_ICON
    }
    push_entry(&mut res, 14, 1, &grp);

    res
}
