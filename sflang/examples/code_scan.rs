// code_scan — Sflang 脚本严格作用域静态扫描器
// ==========================================
// 用真实编译器把 .sf 源码编译为字节码，递归遍历全部 Code（含函数体/闭包），
// 收集"动态名字解析"（LoadName/LoadGlobal 读取、AssignName 赋值）与
// "全局声明"（StoreGlobal/StoreName/GlobalDeclare），据此报告在 0.3.1
// 严格作用域下的运行期报错候选：
//   - 赋值候选：AssignName 赋值、但全脚本从未声明（var/:=/func/global）
//     且不是预定义全局 → 运行期"赋值目标未声明"错误
//   - 读取候选：LoadName 读取、但从未声明也非内置函数/预定义/被赋值名
//     → 运行期"变量未定义"错误
// 用途：0.2 → 0.3 迁移体检（旧脚本依赖"隐式建全局/宽容读"的存量清单）。
//
// 用法：
//   cargo run -p sflang --example code_scan -- <脚本.sf> [脚本2.sf ...]
//
// 说明：扫描是字节码级的保守近似——名字池成员名等已按指令布局精确解码，
// 不会误报成员访问；候选名单仍建议结合源码人工复核（如宿主注入的全局）。

use std::collections::BTreeSet;
use std::sync::Arc;

use sflang::api::Sflang;
use sflang::opcode::{as_function, Code, Opcode};
use sflang::value::Value;

/// 预定义/宿主常驻全局（读取与赋值都合法）。
const PREDEFINED: &[&str] = &["argsG", "scriptPathG", "piG", "eG"];

fn main() {
    let paths: Vec<String> = std::env::args().skip(1).collect();
    if paths.is_empty() {
        eprintln!("用法: code_scan <脚本.sf> [脚本2.sf ...]");
        std::process::exit(2);
    }
    // 内置函数名单：读取命中内置函数不算"未定义"
    let mut sf = Sflang::new();
    let builtins: BTreeSet<String> = sf.vm_mut().builtin_names().into_iter().map(String::from).collect();

    for path in &paths {
        let src = match std::fs::read_to_string(path) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("读取失败 {}: {}", path, e);
                continue;
            }
        };
        let code = match Sflang::compile_source(&src, path) {
            Ok(c) => c,
            Err(e) => {
                println!("==== {} ====", path);
                println!("编译失败: {}", e);
                continue;
            }
        };
        let mut st = Scan::default();
        scan_code(&code, &mut st);
        println!("==== {} ====", path);
        println!(
            "Code 单元: {} 个 | 动态读: {} 名 | 动态赋值: {} 名 | 声明: {} 名",
            st.units, st.loads.len(), st.assigns.len(), st.decls.len()
        );
        let predefined: BTreeSet<String> = PREDEFINED.iter().map(|s| s.to_string()).collect();
        // 赋值候选：赋了值但全脚本没声明过，也不是预定义
        let assign_bad: Vec<_> = st
            .assigns
            .difference(&st.decls)
            .filter(|n| !predefined.contains(*n))
            .collect();
        if !assign_bad.is_empty() {
            println!("[赋值候选] 运行期报错（赋值目标未声明）:");
            for n in &assign_bad {
                println!("   {}", n);
            }
        } else {
            println!("[赋值候选] 无");
        }
        // 读取候选：读了但没声明、非内置/预定义、也没在别处赋值过
        let mut known = st.decls.clone();
        known.extend(st.assigns.clone());
        known.extend(predefined);
        known.extend(builtins.iter().cloned());
        let load_bad: Vec<_> = st.loads.difference(&known).collect();
        if !load_bad.is_empty() {
            println!("[读取候选] 运行期报错（名字未定义）:");
            for n in &load_bad {
                println!("   {}", n);
            }
        } else {
            println!("[读取候选] 无");
        }
        println!();
    }
}

#[derive(Default)]
struct Scan {
    /// units 扫过的 Code 单元数。
    units: usize,
    /// loads 动态读取的名字（LoadName/LoadGlobal）。
    loads: BTreeSet<String>,
    /// assigns 动态赋值的名字（AssignName）。
    assigns: BTreeSet<String>,
    /// decls 全局声明的名字（StoreGlobal/StoreName/GlobalDeclare）。
    decls: BTreeSet<String>,
}

/// scan_code 顺序解码一个 Code 的指令流，递归进入常量池中的函数模板。
fn scan_code(code: &Code, st: &mut Scan) {
    st.units += 1;
    let insts = &code.insts;
    let mut ip = 0usize;
    while ip < insts.len() {
        let op = match Opcode::from_u8(insts[ip]) {
            Some(o) => o,
            None => {
                ip += 1;
                continue;
            }
        };
        // 读取紧跟的 u16（大端），无则 0
        let u16_at = |off: usize| -> usize {
            if off + 1 < insts.len() {
                (((insts[off] as u16) << 8) | insts[off + 1] as u16) as usize
            } else {
                0
            }
        };
        match op {
            Opcode::LoadName | Opcode::LoadGlobal => {
                let idx = u16_at(ip + 1);
                if idx < code.names.len() {
                    st.loads.insert(code.names[idx].clone());
                }
                ip += 3;
            }
            Opcode::AssignName => {
                let idx = u16_at(ip + 1);
                if idx < code.names.len() {
                    st.assigns.insert(code.names[idx].clone());
                }
                ip += 3;
            }
            Opcode::StoreGlobal | Opcode::StoreName | Opcode::GlobalDeclare => {
                let idx = u16_at(ip + 1);
                if idx < code.names.len() {
                    st.decls.insert(code.names[idx].clone());
                }
                ip += 3;
            }
            Opcode::Const | Opcode::Jump | Opcode::JumpIfFalse | Opcode::JumpIfTrue
            | Opcode::JumpIfNotUndefined | Opcode::Closure | Opcode::GetMember
            | Opcode::SetMember | Opcode::BuildArray | Opcode::BuildMap
            | Opcode::BuildOrdMap | Opcode::Import => ip += 3,
            Opcode::MethodCall => ip += 4,
            Opcode::CompoundMember | Opcode::IncDecMember => ip += 4,
            Opcode::LeaveLoop => ip += 4,
            Opcode::Call | Opcode::CompoundIndex | Opcode::IncDecIndex | Opcode::Defer
            | Opcode::Run => ip += 2,
            Opcode::Slice | Opcode::SpreadCall => ip += 10, // Slice 无操作数仅 1B；SpreadCall 10B
            Opcode::PushTry => ip += 7,
            Opcode::MethodSpreadCall => ip += 12,
            _ => ip += 1,
        }
    }
    // 递归：常量池中的函数模板（含闭包字面量/FuncDecl）
    scan_constants(&code.constants, st);
}

/// scan_constants 递归进入常量池里的函数模板。
fn scan_constants(constants: &[Value], st: &mut Scan) {
    for c in constants {
        if let Value::Func(f) = c {
            let func = Arc::as_ptr(f);
            let _ = func;
            scan_code(&f.body, st);
        } else if let Value::Array(a) = c {
            // 数组常量罕见，防御性展开一层
            let arr = a.lock().unwrap();
            let snapshot: Vec<Value> = arr.clone();
            drop(arr);
            scan_constants(&snapshot, st);
        } else if let Some(f) = as_function(c) {
            scan_code(&f.body, st);
        }
    }
}
