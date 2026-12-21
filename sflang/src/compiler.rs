//! compiler.rs — AST → 字节码编译器
//!
//! 设计要点：
//!   - 变量五分类：local（slot 数组）/free（闭包捕获）/globalRef（global 绑定）/
//!     global（globals 回退）/dynamic（运行期校验）
//!   - 作用域语义（0.3.1 起，对标 Go/Charlang）：
//!       * var 与 := 都在当前块内声明新变量（脚本顶层块即全局帧）；
//!         同层重复声明报编译错，遮蔽外层块允许
//!       * = 与复合赋值只赋值不声明：沿 local→free 链编译期解析；落到全局帧的
//!         名字在运行期校验存在（AssignName 严格化），绝不隐式创建
//!       * 读取沿 local→globalRef→free→global（globals→builtins）逐层上溯，
//!         名字任何层都不存在时运行期报富错误（不再返回 undefined）
//!       * global x 在当前块内把名字绑定为全局帧引用（已有则幂等引用，
//!         没有则创建），块内读写作用于全局帧；不跨函数边界
//!   - 顶层无 scope（scopes 为空）：用 top_names/top_global_refs 两个集合
//!     跟踪顶层已声明名字，实现顶层重复声明检查
//!   - 闭包捕获：编译期标记 captured，运行时 OpClosure 提取到 free_vars
//!   - 循环 break/continue 用跳转回填；若穿越 try 语句则改用 OpLeaveLoop，
//!     由 VM 保证穿越的 finally 块仍然执行
//!   - try/catch/finally 用 PushTry/TryBodyEnd/CatchEnd/ExitFinally 三阶段状态机：
//!     try 入口常驻 try 栈直到整条语句结束，finally 在任何离场路径（正常/异常/
//!     return/break/continue）上必然执行
//!
//! 闭包实现：
//!   - 子编译器克隆父作用域链用于 free_vars 解析，编译完成后把克隆链上
//!     新增的 free_vars 回补到父链（支持任意层级嵌套捕获的逐层传递）
//!   - 运行时 OpClosure 按需创建 box（被捕获的 local 装箱共享）
//!   - 一旦 local 被装箱，后续读写自动走 box，实现 live 共享

use std::sync::Arc;

use crate::ast::*;
use crate::function::Function;
use crate::opcode::{Code, FreeSource, Opcode};
use crate::value::Value;

/// CompileError 编译错误。
#[derive(Debug, Clone)]
pub struct CompileError {
    /// msg 错误信息。
    pub msg: String,
    /// line 源码行号（0 表示未知）。
    pub line: u32,
}

impl std::fmt::Display for CompileError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "compile error at line {}: {}", self.line, self.msg)
    }
}

impl std::error::Error for CompileError {}

/// Compiler 编译器。
pub struct Compiler {
    /// code 当前正在构建的 Code（顶层或函数体）。
    code: Code,
    /// file 源码文件名。
    file: String,
    /// loops 循环上下文栈（break/continue 回填）。
    loops: Vec<LoopCtx>,
    /// scopes 作用域栈。空表示顶层（用 globals）。
    scopes: Vec<Scope>,
    /// top_names 顶层（全局帧）已声明的名字集合。
    ///
    /// 顶层没有 Scope（scopes 为空时走 globals），此集合用于顶层的重复声明
    /// 检查：var/:=/func 在顶层重复声明同名名字报编译错。函数体编译使用独立的
    /// 子编译器（top_names 从空开始），不受顶层名字影响（遮蔽允许）。
    top_names: std::collections::HashSet<String>,
    /// top_global_refs 顶层已用 `global` 绑定为全局引用的名字集合。
    ///
    /// 顶层 `global x` 之后，顶层的 `x := v` / `var x` 视为对全局的赋值/冲突，
    /// 而不是重复声明。
    top_global_refs: std::collections::HashSet<String>,
    /// func_local_count 当前函数局部变量总数（用于 slot 分配，函数级唯一）。
    func_local_count: usize,
    /// open_tries 当前词法嵌套中的 try 语句层数。
    ///
    /// break/continue 跳出循环时需要知道穿越了多少层 try（这些 try 的 finally
    /// 必须执行），据此决定发普通 Jump 还是 LeaveLoop。
    open_tries: usize,
}

/// LoopCtx 循环上下文（break/continue 跳转回填）。
///
/// 既用于真正的循环（while/for），也用于 switch（switch 内的 break 跳出 switch）。
/// 通过 is_switch 区分：continue 会跳过 switch 帧继续向外找循环（C 语义）。
struct LoopCtx {
    /// break_jumps 待回填的 break 跳转偏移列表。
    break_jumps: Vec<usize>,
    /// continue_jumps 待回填的 continue 跳转偏移列表。
    continue_jumps: Vec<usize>,
    /// label 循环标签（用于 break label/continue label）。
    label: Option<String>,
    /// is_switch 是否为 switch 帧。switch 帧接受 break，但 continue 会穿透到外层循环。
    is_switch: bool,
    /// try_depth 进入本循环时的 try 语句嵌套层数。
    ///
    /// break/continue 穿越 try 层数 = 当前 open_tries - 本值。
    try_depth: usize,
}

/// Scope 一层作用域（函数作用域或块作用域）。
#[derive(Clone)]
struct Scope {
    /// slots 名字→局部槽位索引。
    slots: std::collections::HashMap<String, usize>,
    /// global_refs 本块内用 `global` 声明、绑定为全局帧引用的名字。
    /// 块内对这些名字的读写都作用于全局帧（优先于同名局部槽位）。
    global_refs: std::collections::HashSet<String>,
    /// captured 被内层函数捕获的变量名集合（仅用于调试）。
    captured: std::collections::HashSet<String>,
    /// free_vars 本函数捕获的外层变量。
    free_vars: Vec<FreeVarEntry>,
    /// is_function 是否为函数体作用域（pop 时设置 num_locals/free_sources）。
    is_function: bool,
}

/// FreeVarEntry 自由变量条目。
#[derive(Clone)]
struct FreeVarEntry {
    /// name 变量名。
    name: String,
    /// is_local true=从外层 local 捕获，false=从外层 free_var 捕获。
    is_local: bool,
    /// index 外层 local slot 或 free_var index。
    index: usize,
}

/// VarKind 变量解析结果。
enum VarKind {
    /// Local 局部变量（slot 索引）。
    Local(usize),
    /// Free 自由变量（捕获索引）。
    Free(usize),
    /// GlobalRef 全局帧引用（当前块内经 `global` 声明绑定）。
    /// 读写都作用于全局帧；名字在全局帧中必然存在（GlobalDeclare 保证）。
    GlobalRef,
    /// Global 全局帧候选（编译期无法证明存在，运行期严格校验）。
    Global,
}

impl Compiler {
    /// new 创建编译器。
    pub fn new(file: &str, func_name: &str) -> Self {
        Compiler {
            code: Code::new(func_name, file),
            file: file.to_string(),
            loops: Vec::new(),
            scopes: Vec::new(),
            top_names: std::collections::HashSet::new(),
            top_global_refs: std::collections::HashSet::new(),
            func_local_count: 0,
            open_tries: 0,
        }
    }

    /// compile_program 编译整个程序为顶层 Code。
    ///
    /// 末尾语句是表达式语句时，不求值后立即丢弃（Pop），而是用 Return 把该值作为
    /// 程序返回值——REPL 依据 vm.run 的 Ok 值回显；脚本执行方（CLI）忽略该值，
    /// 行为不变。其余情况以 ReturnVoid 结束（返回 undefined）。
    pub fn compile_program(prog: &Program) -> Result<Code, CompileError> {
        let mut c = Compiler::new(&prog.file, "<script>");
        if let Some(Stmt::ExprStmt { .. }) = prog.stmts.last() {
            let (head, tail) = prog.stmts.split_at(prog.stmts.len() - 1);
            c.compile_stmts(head)?;
            if let Some(Stmt::ExprStmt { expr, tok }) = tail.first() {
                c.set_line(tok.line);
                c.compile_expr(expr)?;
                c.code.emit(Opcode::Return);
            }
        } else {
            c.compile_stmts(&prog.stmts)?;
        }
        c.code.emit(Opcode::ReturnVoid);
        c.code.num_locals = c.func_local_count;
        Ok(c.code)
    }

    fn compile_stmts(&mut self, stmts: &[Stmt]) -> Result<(), CompileError> {
        for s in stmts {
            self.compile_stmt(s)?;
        }
        Ok(())
    }

    fn set_line(&mut self, line: u32) {
        self.code.set_line(line);
    }

    fn err(&self, tok_line: u32, msg: impl Into<String>) -> CompileError {
        CompileError { msg: msg.into(), line: tok_line }
    }

    /// emit_break_continue 发射 break/continue 跳转并登记回填。
    ///
    /// 目标循环由 target_idx 指定。若跳转会穿越 try 语句（目标循环的 try_depth
    /// 小于当前嵌套层数），这些 try 的 finally 必须执行，改发 OpLeaveLoop，
    /// 由 VM 逐层离开 try 入口（有 finally 的先进入并挂起本跳转）；
    /// 否则发普通 Jump。两种布局的跳转目标都在 off+1..off+3，统一用 patch_u16 回填。
    fn emit_break_continue(&mut self, target_idx: usize, is_break: bool) {
        let crossed = self.open_tries.saturating_sub(self.loops[target_idx].try_depth);
        let off = if crossed > 0 {
            self.code.emit_leave_loop(crossed as u8)
        } else {
            self.code.emit_u16(Opcode::Jump, 0)
        };
        if is_break {
            self.loops[target_idx].break_jumps.push(off);
        } else {
            self.loops[target_idx].continue_jumps.push(off);
        }
    }

    /// emit_const_checked 添加常量并发射 Const 指令（含索引上限检查）。
    fn emit_const_checked(&mut self, v: Value, line: u32) -> Result<(), CompileError> {
        let idx = self.code.add_const(v);
        if idx > u16::MAX as usize {
            return Err(self.err(line, "常量池过大（超过 65535 项），请拆分函数或减少字面量"));
        }
        self.code.emit_u16(Opcode::Const, idx as u16);
        Ok(())
    }

    /// add_name_checked 添加名字并检查 u16 索引上限。
    fn add_name_checked(&mut self, name: &str, line: u32) -> Result<usize, CompileError> {
        let idx = self.code.add_name(name);
        if idx > u16::MAX as usize {
            return Err(self.err(line, "名字池过大（超过 65535 项），请拆分函数"));
        }
        Ok(idx)
    }

    /// emit_jump_checked 发射跳转指令并检查 u16 地址上限。
    fn emit_jump_checked(&mut self, op: Opcode, line: u32) -> Result<usize, CompileError> {
        if self.code.insts.len() > u16::MAX as usize {
            return Err(self.err(line, "函数体过大（字节码超过 64KB），请拆分函数"));
        }
        Ok(self.code.emit_u16(op, 0))
    }

    /// patch_jump_checked 回填跳转目标并检查 u16 地址上限。
    fn patch_jump_checked(&mut self, off: usize, line: u32) -> Result<(), CompileError> {
        let target = self.code.insts.len();
        if target > u16::MAX as usize {
            return Err(self.err(line, "函数体过大（字节码超过 64KB），请拆分函数"));
        }
        self.code.patch_u16(off, target as u16);
        Ok(())
    }

    // ---- 作用域管理 ----

    fn push_scope(&mut self, is_function: bool) {
        self.scopes.push(Scope {
            slots: std::collections::HashMap::new(),
            global_refs: std::collections::HashSet::new(),
            captured: std::collections::HashSet::new(),
            free_vars: Vec::new(),
            is_function,
        });
    }

    fn pop_scope(&mut self) -> Scope {
        self.scopes.pop().expect("scope stack underflow")
    }

    /// declare_local 在当前作用域声明局部变量，返回函数级槽位索引。
    /// slot 索引相对于整个函数（非 per-scope），块作用域共享函数的 slot 空间。
    ///
    /// 检查两条（0.3.1 作用域语义）：
    ///   1. 名字在当前函数内已被 `global` 绑定（函数级语义）→ 冲突报错；
    ///   2. 同层（当前块）内名字已声明（slot）→ 重复声明报错。
    /// 遮蔽外层块的普通局部变量允许。
    fn declare_local(&mut self, name: &str, line: u32) -> Result<usize, CompileError> {
        if self.scopes.is_empty() {
            // 顶层无 scope：由调用方负责顶层名字检查（top_names）
            return Ok(usize::MAX);
        }
        if self.has_global_ref_in_function(name) {
            return Err(self.err(line, format!(
                "'{}' 已用 global 声明为全局引用（当前层内生效），不能再声明为局部变量（如需给全局赋值请用 '=' 或 ':='）",
                name,
            )));
        }
        if self.scopes.last().unwrap().slots.contains_key(name) {
            return Err(self.err(line, format!(
                "'{}' 在同一块内重复声明 (可能原因：同一作用域内 var/:= 声明了两次，或函数参数与局部变量同名；如需遮蔽外层变量请确认声明的层级)",
                name,
            )));
        }
        // 分配新 slot（函数级唯一）
        let slot = self.func_local_count;
        self.func_local_count += 1;
        self.scopes.last_mut().unwrap().slots.insert(name.to_string(), slot);
        Ok(slot)
    }

    /// declare_top 在顶层（全局帧）声明名字，重复声明报错。
    /// 返回 Err 表示顶层重复声明。
    fn declare_top(&mut self, name: &str, line: u32) -> Result<(), CompileError> {
        if self.top_global_refs.contains(name) {
            return Err(self.err(line, format!(
                "'{}' 在顶层已用 global 声明为全局引用，不能再重复声明（如需赋值请用 '='）",
                name,
            )));
        }
        if !self.top_names.insert(name.to_string()) {
            return Err(self.err(line, format!(
                "'{}' 在顶层（全局帧）重复声明 (可能原因：同一脚本内 var/:=/func 声明了两次同名名字)",
                name,
            )));
        }
        Ok(())
    }

    /// resolve_free 查找自由变量（捕获外层变量）。
    /// 在外层函数作用域中查找，自动补中间层的 free_var。
    fn resolve_free(&mut self, name: &str) -> Option<usize> {
        if self.scopes.is_empty() {
            return None;
        }
        // 找到当前函数作用域的位置
        let cur_func_idx = self.find_cur_function_scope()?;
        // 先查已有 free_vars
        let existing = self.scopes[cur_func_idx].free_vars.iter().position(|fv| fv.name == name);
        if let Some(i) = existing {
            return Some(i);
        }
        // 在当前函数作用域之外查找变量（从内到外遍历所有作用域，含块作用域）。
        // 找到后，给从声明点到当前函数作用域之间的每一层补 free_var。
        //
        // 作用域链结构示例（cur_func_idx = 3）：
        //   [0: 外层函数] [1: 外层块] [2: 本函数] [3: 本函数内的块]
        // 若变量在 scope[1] 声明，需给 scope[2] 补 free_var（is_local=false, index=外层的 free_var idx）。
        // 若变量在 scope[0] 声明，需给 scope[1]、scope[2] 补 free_var。
        let mut found_at = None;
        let mut found_slot = 0;
        let mut search_idx = cur_func_idx;
        while search_idx > 0 {
            search_idx -= 1;
            if let Some(&slot) = self.scopes[search_idx].slots.get(name) {
                found_at = Some(search_idx);
                found_slot = slot;
                break;
            }
        }
        if let Some(decl_idx) = found_at {
            self.scopes[decl_idx].captured.insert(name.to_string());
            // 从声明点的下一层到当前函数作用域，逐层补 free_var。
            // 块作用域也参与 free_var 传播（块作用域的 free_vars 会被父函数的 compile_func_lit 使用）。
            let mut last_is_local = true;
            let mut last_index = found_slot;
            let mut mid = decl_idx + 1;
            while mid <= cur_func_idx {
                // 只给函数作用域和当前作用域补 free_var（块作用域的 free_var 不被 OpClosure 使用）
                if self.scopes[mid].is_function || mid == cur_func_idx {
                    let fv_idx = self.scopes[mid].free_vars.len();
                    self.scopes[mid].free_vars.push(FreeVarEntry {
                        name: name.to_string(),
                        is_local: last_is_local,
                        index: last_index,
                    });
                    last_is_local = false;
                    last_index = fv_idx;
                }
                mid += 1;
            }
            return Some(last_index);
        }
        None
    }

    /// find_cur_function_scope 找到当前所在函数作用域的索引。
    fn find_cur_function_scope(&self) -> Option<usize> {
        for (i, s) in self.scopes.iter().enumerate().rev() {
            if s.is_function {
                return Some(i);
            }
        }
        None
    }

    /// resolve_in_function 在当前函数的作用域链（含嵌套块）内解析名字绑定。
    ///
    /// 每层先查 global_refs（本函数内任意块的 `global` 绑定，函数级生效），
    /// 再查局部槽位。遇到函数作用域边界停止（global 声明不跨函数边界，
    /// 对齐 Python 语义）。走完整个链都没遇到函数边界 = 当前处于顶层
    /// （全局帧）的块中，顶层 global 绑定（top_global_refs）同样生效。
    fn resolve_in_function(&self, name: &str) -> Option<VarKind> {
        for s in self.scopes.iter().rev() {
            if s.global_refs.contains(name) {
                return Some(VarKind::GlobalRef);
            }
            if let Some(&slot) = s.slots.get(name) {
                return Some(VarKind::Local(slot));
            }
            if s.is_function {
                return None;
            }
        }
        if self.top_global_refs.contains(name) {
            return Some(VarKind::GlobalRef);
        }
        None
    }

    /// has_global_ref_in_function 名字在当前函数内（任意块）是否已被
    /// `global` 绑定。global 绑定为函数级语义（对齐 Python）：一旦声明，
    /// 整个函数内该名字的声明/读写都受其约束。顶层块中无函数边界时
    /// 检查顶层绑定集（top_global_refs）。
    fn has_global_ref_in_function(&self, name: &str) -> bool {
        for s in self.scopes.iter().rev() {
            if s.global_refs.contains(name) {
                return true;
            }
            if s.is_function {
                return false;
            }
        }
        self.top_global_refs.contains(name)
    }

    /// has_slot_in_function 名字在当前函数内（任意块）是否已有局部槽位。
    /// 仅用于 `global` 声明的冲突检查：顶层块中无函数边界时，顶层已声明
    /// 名字（top_names）与之同层，同样冲突。
    fn has_slot_in_function(&self, name: &str) -> bool {
        for s in self.scopes.iter().rev() {
            if s.slots.contains_key(name) {
                return true;
            }
            if s.is_function {
                return false;
            }
        }
        self.top_names.contains(name)
    }

    fn resolve_var(&mut self, name: &str) -> VarKind {
        // 1) 当前函数作用域链（local slot / global 绑定）
        if let Some(kind) = self.resolve_in_function(name) {
            return kind;
        }
        // 2) 外层函数（闭包捕获，逐层上溯）
        if let Some(idx) = self.resolve_free(name) {
            return VarKind::Free(idx);
        }
        // 3) 全局帧候选：编译期无法证明存在（宿主注入/import 合并/预定义），
        //    由运行期 LoadName/AssignName 严格校验（不存在报错，不再宽容）。
        VarKind::Global
    }

    fn emit_load_var(&mut self, name: &str) {
        match self.resolve_var(name) {
            VarKind::Local(slot) => { self.code.emit_u16(Opcode::LoadLocal, slot as u16); }
            VarKind::Free(idx) => { self.code.emit_u16(Opcode::LoadFree, idx as u16); }
            // globalRef 与 global 读取都走 LoadName：globalRef 的名字已由
            // GlobalDeclare 保证存在于全局帧；global 由运行期严格校验。
            VarKind::GlobalRef | VarKind::Global => {
                let idx = self.code.add_name(name);
                self.code.emit_u16(Opcode::LoadName, idx as u16);
            }
        }
    }

    /// emit_store_var 处理 var 声明：函数内为 local，顶层为 global。
    ///
    /// 名字已被 `global` 绑定（函数级）时冲突报错（var 始终声明当前块；
    /// 想给全局赋值请用 `=` 或 `:=`）。同层重复声明报编译错（遮蔽外层块
    /// 允许）；顶层用 top_names 检查。
    fn emit_store_var(&mut self, name: &str, line: u32) -> Result<(), CompileError> {
        if self.scopes.is_empty() {
            self.declare_top(name, line)?;
            let idx = self.code.add_name(name);
            self.code.emit_u16(Opcode::StoreGlobal, idx as u16);
            return Ok(());
        }
        if self.has_global_ref_in_function(name) {
            return Err(self.err(line, format!(
                "'{}' 已用 global 声明为全局引用（当前层内生效），var 不能再声明为局部变量（给全局赋值请用 '=' 或 ':='）",
                name,
            )));
        }
        let slot = self.declare_local(name, line)?;
        self.code.emit_u16(Opcode::StoreLocal, slot as u16);
        Ok(())
    }

    /// emit_decl_assign 处理短声明 `name := value`（值已在栈顶）。
    ///
    /// 语义：当前块内声明新变量；若名字已被 `global` 绑定为全局引用（函数级，
    /// 含顶层绑定），则改为对全局帧赋值（StoreGlobal），不新建局部、不算重复
    /// 声明。调用方保证栈顶为 value（语句位置直接消费；表达式位置先 Dup）。
    fn emit_decl_assign(&mut self, name: &str, line: u32) -> Result<(), CompileError> {
        if self.scopes.is_empty() {
            if self.top_global_refs.contains(name) {
                let idx = self.code.add_name(name);
                self.code.emit_u16(Opcode::StoreGlobal, idx as u16);
                return Ok(());
            }
            self.declare_top(name, line)?;
            let idx = self.code.add_name(name);
            self.code.emit_u16(Opcode::StoreGlobal, idx as u16);
            return Ok(());
        }
        // 已被 global 绑定（本函数任意块）：:= 退化为对全局帧的赋值
        if self.has_global_ref_in_function(name) {
            let idx = self.code.add_name(name);
            self.code.emit_u16(Opcode::StoreGlobal, idx as u16);
            return Ok(());
        }
        let slot = self.declare_local(name, line)?;
        self.code.emit_u16(Opcode::StoreLocal, slot as u16);
        Ok(())
    }

    /// emit_assign_var 处理赋值（`=` / 复合赋值 / 自增自减的写回，不声明新变量）。
    ///
    /// GlobalRef（global 绑定）写全局帧（StoreGlobal，名字必然已存在）；
    /// Global 回退走 AssignName，由运行期严格校验名字存在（不存在报错，
    /// 不再隐式创建全局——0.3.1 作用域语义）。
    fn emit_assign_var(&mut self, name: &str) {
        match self.resolve_var(name) {
            VarKind::Local(slot) => { self.code.emit_u16(Opcode::StoreLocal, slot as u16); }
            VarKind::Free(idx) => { self.code.emit_u16(Opcode::StoreFree, idx as u16); }
            VarKind::GlobalRef => {
                let idx = self.code.add_name(name);
                self.code.emit_u16(Opcode::StoreGlobal, idx as u16);
            }
            VarKind::Global => {
                let idx = self.code.add_name(name);
                self.code.emit_u16(Opcode::AssignName, idx as u16);
            }
        }
    }

    // ---- 语句编译 ----

    fn compile_stmt(&mut self, stmt: &Stmt) -> Result<(), CompileError> {
        match stmt {
            Stmt::ExprStmt { expr, tok } => {
                self.set_line(tok.line);
                self.compile_expr(expr)?;
                self.code.emit(Opcode::Pop);
            }
            Stmt::VarDecl { name, value, tok } => {
                self.set_line(tok.line);
                match value {
                    Some(e) => self.compile_expr(e)?,
                    None => { self.code.emit(Opcode::Null); }
                }
                self.emit_store_var(name, tok.line)?;
            }
            Stmt::FuncDecl { func, tok } => {
                self.set_line(tok.line);
                // 先声明 name（让函数体内能引用自身实现递归）
                // declare_local 在编译期分配 slot，运行时 Closure 后才赋值
                // 函数体内引用 name 会走 resolve_free（捕获外层 local，运行时通过 box 共享）
                // 同层重复声明（含顶层 func 重名）报编译错（0.3.1 作用域语义）
                let slot = if self.scopes.is_empty() {
                    self.declare_top(&func.name, tok.line)?;
                    usize::MAX
                } else {
                    self.declare_local(&func.name, tok.line)?
                };
                let is_global = slot == usize::MAX;
                let f = self.compile_func_lit(func)?;
                let idx = self.code.add_const(Value::Func(Arc::new(f)));
                self.code.emit_u16(Opcode::Closure, idx as u16);
                // 存到已声明的 slot（不重新声明）
                if is_global {
                    let name_idx = self.code.add_name(&func.name);
                    self.code.emit_u16(Opcode::StoreGlobal, name_idx as u16);
                } else {
                    self.code.emit_u16(Opcode::StoreLocal, slot as u16);
                }
            }
            Stmt::DeclAssign { name, value, tok } => {
                self.set_line(tok.line);
                // 短声明语句 `name := value`（当前块内声明新变量；名字已被
                // global 绑定时退化为对全局帧的赋值，见 emit_decl_assign）
                self.compile_expr(value)?;
                self.emit_decl_assign(name, tok.line)?;
            }
            Stmt::GlobalDecl { names, tok } => {
                self.set_line(tok.line);
                // global 声明：每个名字做冲突检查、记录绑定、发射 GlobalDeclare。
                // GlobalDeclare 运行期语义：全局帧已有该名字则无操作（幂等引用），
                // 没有则创建（值为 undefined）。
                for name in names {
                    if self.scopes.is_empty() {
                        // 顶层直接声明：global 是幂等引用，允许重复声明同一名字；
                        // 但若顶层已用 var/:= 声明为变量，则视为冲突。
                        if !self.top_global_refs.insert(name.clone()) {
                            continue; // 幂等：重复 global 同名无操作
                        }
                        if self.top_names.contains(name) {
                            return Err(self.err(tok.line, format!(
                                "'{}' 已在顶层声明为变量，不能再 global 绑定（两者语义冲突）",
                                name,
                            )));
                        }
                    } else {
                        // 处于块中：要么在某层函数内，要么在顶层（全局帧）的块中。
                        match self.find_cur_function_scope() {
                            Some(fi) => {
                                // 函数级语义：函数内任意块已声明局部 → 冲突；
                                // 函数内任意块已 global 绑定 → 幂等跳过。
                                // 绑定记录在函数作用域上（块 pop 后仍对整个函数生效）。
                                if self.scopes[fi].slots.contains_key(name) {
                                    return Err(self.err(tok.line, format!(
                                        "'{}' 在本函数内已声明为局部变量，不能再 global 绑定（两者语义冲突）",
                                        name,
                                    )));
                                }
                                if self.scopes[fi].global_refs.contains(name) {
                                    continue; // 幂等：重复 global 同名无操作
                                }
                                self.scopes[fi].global_refs.insert(name.clone());
                            }
                            None => {
                                // 顶层块中（如 if/for 块内）：与顶层 var/:=/func
                                // 同层（全局帧），互斥规则一致；重复 global 幂等。
                                if self.top_names.contains(name) {
                                    return Err(self.err(tok.line, format!(
                                        "'{}' 已在顶层声明为变量，不能再 global 绑定（两者语义冲突）",
                                        name,
                                    )));
                                }
                                if !self.top_global_refs.insert(name.clone()) {
                                    continue; // 幂等：重复 global 同名无操作
                                }
                            }
                        }
                    }
                    let idx = self.add_name_checked(name, tok.line)?;
                    self.code.emit_u16(Opcode::GlobalDeclare, idx as u16);
                }
            }
            Stmt::IfStmt { cond, then, elif_conds, elif_bodies, else_block, tok } => {
                self.set_line(tok.line);
                self.compile_expr(cond)?;
                let jump_to_next = self.code.emit_u16(Opcode::JumpIfFalse, 0);
                self.compile_scoped_block(then)?;
                let mut end_jumps = vec![self.code.emit_u16(Opcode::Jump, 0)];
                self.code.patch_u16(jump_to_next, self.code.insts.len() as u16);
                for (ec, eb) in elif_conds.iter().zip(elif_bodies.iter()) {
                    self.compile_expr(ec)?;
                    let jf = self.code.emit_u16(Opcode::JumpIfFalse, 0);
                    self.compile_scoped_block(eb)?;
                    end_jumps.push(self.code.emit_u16(Opcode::Jump, 0));
                    self.code.patch_u16(jf, self.code.insts.len() as u16);
                }
                if let Some(eb) = else_block {
                    self.compile_scoped_block(eb)?;
                }
                let end = self.code.insts.len() as u16;
                for j in end_jumps {
                    self.code.patch_u16(j, end);
                }
            }
            Stmt::WhileStmt { cond, body, tok, label } => {
                self.set_line(tok.line);
                let start = self.code.insts.len();
                self.loops.push(LoopCtx { break_jumps: vec![], continue_jumps: vec![], label: label.clone(), is_switch: false, try_depth: self.open_tries });
                self.compile_expr(cond)?;
                let j_end = self.code.emit_u16(Opcode::JumpIfFalse, 0);
                self.compile_scoped_block(body)?;
                self.code.emit_u16(Opcode::Jump, start as u16);
                let end = self.code.insts.len();
                self.code.patch_u16(j_end, end as u16);
                let lc = self.loops.pop().unwrap();
                for j in lc.break_jumps { self.code.patch_u16(j, end as u16); }
                for j in lc.continue_jumps { self.code.patch_u16(j, start as u16); }
            }
            Stmt::ForStmt { init, cond, post, body, tok, label } => {
                self.set_line(tok.line);
                // for (init; cond; post) body
                // 整体包一层块作用域，使 init 声明的循环变量（如 i）限于 for 内可见。
                // body 再嵌套一层块作用域（body 内变量不泄漏到 cond/post）。
                self.push_scope(false);
                if let Some(s) = init {
                    self.compile_stmt(s)?;
                }
                let start = self.code.insts.len();
                self.loops.push(LoopCtx { break_jumps: vec![], continue_jumps: vec![], label: label.clone(), is_switch: false, try_depth: self.open_tries });
                if let Some(c) = cond {
                    self.compile_expr(c)?;
                    let j_end = self.code.emit_u16(Opcode::JumpIfFalse, 0);
                    // 注：j_end 在循环结束 patch
                    self.compile_scoped_block(body)?;
                    // continue 跳到 post
                    let continue_target = self.code.insts.len();
                    if let Some(p) = post {
                        self.compile_stmt(p)?;
                    }
                    self.code.emit_u16(Opcode::Jump, start as u16);
                    let end = self.code.insts.len();
                    self.code.patch_u16(j_end, end as u16);
                    let lc = self.loops.pop().unwrap();
                    for j in lc.break_jumps { self.code.patch_u16(j, end as u16); }
                    for j in lc.continue_jumps { self.code.patch_u16(j, continue_target as u16); }
                } else {
                    // 无 cond：无限循环
                    self.compile_scoped_block(body)?;
                    let continue_target = self.code.insts.len();
                    if let Some(p) = post {
                        self.compile_stmt(p)?;
                    }
                    self.code.emit_u16(Opcode::Jump, start as u16);
                    // 无退出点（除非 break）
                    let lc = self.loops.pop().unwrap();
                    // break 跳到这里（实际上无 cond 的 for 只能 break 退出）
                    let end = self.code.insts.len();
                    for j in lc.break_jumps { self.code.patch_u16(j, end as u16); }
                    for j in lc.continue_jumps { self.code.patch_u16(j, continue_target as u16); }
                }
                self.pop_scope();
            }
            Stmt::ForInStmt { index_var, var, iter, body, tok, label } => {
                self.set_line(tok.line);
                // for-in 编译为（在块作用域内，所有变量都是 local）：
                //   eval iter -> __iter
                //   __idx = 0
                //   start:
                //   __idx < len(__iter) ? 否则跳 end
                //   var = __iter[__idx]
                //   [index_var = __idx]
                //   body
                //   continue_target:
                //   __idx = __idx + 1
                //   jump start
                //   end:
                self.push_scope(false);
                let iter_slot = self.declare_local("__forin_iter", tok.line)?;
                let idx_slot = self.declare_local("__forin_idx", tok.line)?;

                // 先编译 iter 表达式再声明循环变量，避免 `for x in x` 中
                // 迭代对象被刚声明的（运行时仍为 undefined 的）局部变量遮蔽。
                self.compile_expr(iter)?;
                // 存到 __iter
                self.code.emit_u16(Opcode::StoreLocal, iter_slot as u16);
                // 循环变量与下标变量的声明推迟到 iter 求值之后
                let var_slot = self.declare_local(var, tok.line)?;
                let index_slot_opt = if let Some(iv) = index_var {
                    Some(self.declare_local(iv, tok.line)?)
                } else {
                    None
                };
                // __keys = keys(__iter) —— 统一用 keys() 获取索引数组
                //   object → string 键数组；array → [0,1,2...]；string → [0,1,2...]
                // 这样后续用 __keys[__idx] 取 key，再用 __iter[key] 取 value
                // 解决了 object 不能用 int 索引的问题
                let keys_slot = self.declare_local("__forin_keys", tok.line)?;
                let key_slot = self.declare_local("__forin_key", tok.line)?;
                let keys_name_idx = self.code.add_name("keys");
                self.code.emit_u16(Opcode::LoadName, keys_name_idx as u16);
                self.code.emit_u16(Opcode::LoadLocal, iter_slot as u16);
                self.code.emit_u8(Opcode::Call, 1);
                self.code.emit_u16(Opcode::StoreLocal, keys_slot as u16);
                // __idx = 0
                let zero_idx = self.code.add_const(Value::Int(0));
                self.code.emit_u16(Opcode::Const, zero_idx as u16);
                self.code.emit_u16(Opcode::StoreLocal, idx_slot as u16);

                let start = self.code.insts.len();
                self.loops.push(LoopCtx { break_jumps: vec![], continue_jumps: vec![], label: label.clone(), is_switch: false, try_depth: self.open_tries });

                // 压入 __idx（LT 的左操作数先压）
                self.code.emit_u16(Opcode::LoadLocal, idx_slot as u16);
                // 计算 len(__keys)
                let len_name_idx = self.code.add_name("len");
                self.code.emit_u16(Opcode::LoadName, len_name_idx as u16);
                self.code.emit_u16(Opcode::LoadLocal, keys_slot as u16);
                self.code.emit_u8(Opcode::Call, 1);
                // 栈：[idx, len]
                self.code.emit(Opcode::LT);
                let j_end = self.code.emit_u16(Opcode::JumpIfFalse, 0);

                // __key = __keys[__idx]
                self.code.emit_u16(Opcode::LoadLocal, keys_slot as u16);
                self.code.emit_u16(Opcode::LoadLocal, idx_slot as u16);
                self.code.emit(Opcode::IndexGet);
                self.code.emit_u16(Opcode::StoreLocal, key_slot as u16);

                // var = __iter[__key]（object 用 string 键，array/string 用 int 键）
                self.code.emit_u16(Opcode::LoadLocal, iter_slot as u16);
                self.code.emit_u16(Opcode::LoadLocal, key_slot as u16);
                self.code.emit(Opcode::IndexGet);
                self.code.emit_u16(Opcode::StoreLocal, var_slot as u16);

                // index_var = __key（如果有）—— object 时是 string 键，array 时是 int 索引
                if let Some(slot) = index_slot_opt {
                    self.code.emit_u16(Opcode::LoadLocal, key_slot as u16);
                    self.code.emit_u16(Opcode::StoreLocal, slot as u16);
                }

                // body
                self.compile_block(body)?;

                // continue_target: __idx = __idx + 1
                let continue_target = self.code.insts.len();
                self.code.emit_u16(Opcode::LoadLocal, idx_slot as u16);
                let one_idx = self.code.add_const(Value::Int(1));
                self.code.emit_u16(Opcode::Const, one_idx as u16);
                self.code.emit(Opcode::Add);
                self.code.emit_u16(Opcode::StoreLocal, idx_slot as u16);

                // jump start
                self.code.emit_u16(Opcode::Jump, start as u16);

                // end:
                let end = self.code.insts.len();
                self.code.patch_u16(j_end, end as u16);
                let lc = self.loops.pop().unwrap();
                for j in lc.break_jumps { self.code.patch_u16(j, end as u16); }
                for j in lc.continue_jumps { self.code.patch_u16(j, continue_target as u16); }
                self.pop_scope();
            }
            Stmt::BreakStmt { tok, label } => {
                self.set_line(tok.line);
                // break label：从内到外查找匹配标签的循环；普通 break：最内层循环。
                let target_idx = match label {
                    Some(lbl) => {
                        let mut found = None;
                        for (i, lc) in self.loops.iter().enumerate().rev() {
                            if lc.label.as_deref() == Some(lbl.as_str()) {
                                found = Some(i);
                                break;
                            }
                        }
                        match found {
                            Some(i) => i,
                            None => return Err(self.err(tok.line, format!("break {} 找不到对应的标签循环", lbl))),
                        }
                    }
                    None => {
                        if self.loops.is_empty() {
                            return Err(self.err(tok.line, "break 不在循环内"));
                        }
                        self.loops.len() - 1
                    }
                };
                self.emit_break_continue(target_idx, true);
            }
            Stmt::ContinueStmt { tok, label } => {
                self.set_line(tok.line);
                // continue label：从内到外查找匹配标签的循环；
                // 普通 continue：最内层非 switch 的循环（continue 穿透 switch 帧，C 语义）。
                let target_idx = match label {
                    Some(lbl) => {
                        let mut found = None;
                        for (i, lc) in self.loops.iter().enumerate().rev() {
                            if lc.label.as_deref() == Some(lbl.as_str()) {
                                found = Some(i);
                                break;
                            }
                        }
                        match found {
                            Some(i) => i,
                            None => return Err(self.err(tok.line, format!("continue {} 找不到对应的标签循环", lbl))),
                        }
                    }
                    None => {
                        let mut found = None;
                        for i in (0..self.loops.len()).rev() {
                            if !self.loops[i].is_switch {
                                found = Some(i);
                                break;
                            }
                        }
                        match found {
                            Some(i) => i,
                            None => return Err(self.err(tok.line, "continue 不在循环内")),
                        }
                    }
                };
                self.emit_break_continue(target_idx, false);
            }
            Stmt::ReturnStmt { value, tok } => {
                self.set_line(tok.line);
                match value {
                    Some(e) => self.compile_expr(e)?,
                    None => { self.code.emit(Opcode::Null); }
                }
                self.code.emit(Opcode::Return);
            }
            Stmt::TryStmt { try_block, catch_var, catch_block, finally_block, tok } => {
                self.set_line(tok.line);
                // 编译 try/catch/finally 结构（三阶段状态机，入口常驻 try 栈）：
                //
                //   PushTry catch_ip, finally_ip, end_ip   ; 0xFFFF 表示对应块不存在
                //   <try body>
                //   TryBodyEnd        ; body 正常结束 → 进 finally（若有，挂起为空）或弹出入口
                //   Jump end          ; 无 finally 时由 TryBodyEnd 弹出入口后顺序执行
                // catch_ip:
                //   StoreLocal var / Pop   ; 绑定异常值到 catch 变量，或丢弃（catch 无变量）
                //   <catch body>
                //   CatchEnd          ; catch 正常结束 → 进 finally（若有）或弹出入口
                // finally_ip:
                //   <finally body>
                //   ExitFinally       ; 弹出入口：恢复挂起的 return/throw/跳转，或继续到 end
                // end:
                //
                // 语义保证：body/catch 中的 throw、return、break/continue 都会先经过
                // finally（由 VM 的 LeaveLoop/PushTry 状态机挂起与恢复）；finally 自身的
                // return/throw 覆盖先前挂起的控制流（与 JS/Java 语义一致）。
                if catch_block.is_none() && finally_block.is_none() {
                    return Err(self.err(tok.line, "try 后必须有 catch 或 finally 块"));
                }
                self.push_scope(false);
                self.open_tries += 1;
                let push_try_off = self.code.emit_push_try();
                self.compile_block(try_block)?;
                self.code.emit(Opcode::TryBodyEnd);
                let jump_after_body = self.emit_jump_checked(Opcode::Jump, tok.line)?;
                // catch 块（可能无 catch，catch_ip 用占位值先记位置）
                let catch_ip = self.code.insts.len() as u16;
                let has_catch = catch_block.is_some();
                if let Some(block) = catch_block {
                    // 异常值已在栈顶：有变量则绑定，无变量则弹出丢弃
                    match catch_var {
                        Some(var) => {
                            let slot = self.declare_local(var, tok.line)?;
                            self.code.emit_u16(Opcode::StoreLocal, slot as u16);
                        }
                        None => { self.code.emit(Opcode::Pop); }
                    }
                    self.compile_block(block)?;
                    self.code.emit(Opcode::CatchEnd);
                }
                // finally 块
                let finally_ip = self.code.insts.len() as u16;
                let has_finally = finally_block.is_some();
                if let Some(fb) = finally_block {
                    self.compile_block(fb)?;
                    self.code.emit(Opcode::ExitFinally);
                }
                // end：回填
                let end = self.code.insts.len() as u16;
                self.patch_jump_checked(jump_after_body, tok.line)?;
                let catch_enc = if has_catch { catch_ip } else { u16::MAX };
                let finally_enc = if has_finally { finally_ip } else { u16::MAX };
                self.code.patch_push_try(push_try_off, catch_enc, finally_enc, end);
                self.open_tries -= 1;
                self.pop_scope();
            }
            Stmt::DeferStmt { call, tok } => {
                self.set_line(tok.line);
                // defer 调用：编译 call 表达式，但用 OpDefer 注册
                // 编译 callee 和 args，再用 OpDefer
                if let Expr::CallExpr { callee, args, .. } = call {
                    self.compile_expr(callee)?;
                    for a in args {
                        self.compile_expr(a)?;
                    }
                    self.code.emit_u8(Opcode::Defer, args.len() as u8);
                } else {
                    return Err(self.err(tok.line, "defer 后必须是函数调用"));
                }
            }
            Stmt::RunStmt { call, tok } => {
                self.set_line(tok.line);
                // run 关键字：编译 call 表达式，用 OpRun 启动新线程
                if let Expr::CallExpr { callee, args, .. } = call {
                    self.compile_expr(callee)?;
                    for a in args {
                        self.compile_expr(a)?;
                    }
                    self.code.emit_u8(Opcode::Run, args.len() as u8);
                } else {
                    return Err(self.err(tok.line, "run 后必须是函数调用"));
                }
            }
            Stmt::ThrowStmt { expr, tok } => {
                self.set_line(tok.line);
                self.compile_expr(expr)?;
                self.code.emit(Opcode::Throw);
            }
            Stmt::ImportStmt { path, tok } => {
                self.set_line(tok.line);
                // import "path"：路径入名字池，发射 OpImport <u16 name_idx>
                // VM 负责加载、编译、执行目标脚本，顶层定义合并到当前全局环境
                let idx = self.code.add_name(path);
                self.code.emit_u16(Opcode::Import, idx as u16);
            }
            Stmt::SwitchStmt { value, cases, default, tok } => {
                self.set_line(tok.line);
                // switch 编译为等值匹配链（默认不贯穿）。
                //
                // 将待匹配值存入临时局部变量 __sw（避免在栈上保留值，与 return 的
                // 栈语义更简单安全）。每个 case 测试时从局部变量读取并比较。
                //
                //   <eval value>; StoreLocal __sw
                //   case_i: LoadLocal __sw; <eval caseval_i>; Eq; JumpIfFalse case_{i+1}
                //           <body_i>; Jump end
                //   case_{n}: ... 最后一个 JumpIfFalse 跳到 default_label（若有）
                //   default_label: <default body>   （若无 default 则 default_label == end）
                //   end:
                // 待匹配值的存储策略：
                //   - 函数内（有 scope）：存入局部变量 __swN（StoreLocal/LoadLocal）
                //   - 顶层（无 scope）：用栈保留（Dup 复制供每个 case 比较，最后 Pop 清除），
                //     避免污染全局命名空间。
                let is_local_scope = !self.scopes.is_empty();
                let sw_slot = if is_local_scope {
                    Some(self.declare_local(&format!("__sw{}", self.func_local_count), tok.line)?)
                } else {
                    None
                };
                self.compile_expr(value)?;
                if let Some(slot) = sw_slot {
                    self.code.emit_u16(Opcode::StoreLocal, slot as u16);
                }
                // 顶层：值留在栈上 [val]，供各 case 的 Dup 比较

                // switch 入 loops 栈（is_switch=true）：case body 内的 break 跳出 switch。
                self.loops.push(LoopCtx {
                    break_jumps: vec![],
                    continue_jumps: vec![],
                    label: None,
                    is_switch: true,
                    try_depth: self.open_tries,
                });

                // 收集每个 case 测试的 JumpIfFalse 占位偏移，稍后回填到下一测试起点。
                let mut test_fail_jumps: Vec<usize> = Vec::new();
                // 每个 case body 末尾的 Jump end 占位偏移。
                let mut body_end_jumps: Vec<usize> = Vec::new();

                for (case_val, body) in cases.iter() {
                    // 本 case 测试起点：回填上一个 case 的 JumpIfFalse 指向此处。
                    if let Some(prev_jf) = test_fail_jumps.last() {
                        let off = self.code.insts.len() as u16;
                        self.code.patch_u16(*prev_jf, off);
                    }
                    if let Some(slot) = sw_slot {
                        self.code.emit_u16(Opcode::LoadLocal, slot as u16);
                    } else {
                        // 顶层：Dup 复制栈上的待匹配值
                        self.code.emit(Opcode::Dup);
                    }
                    self.compile_expr(case_val)?;
                    self.code.emit(Opcode::Eq);                           // [bool]
                    let jf = self.code.emit_u16(Opcode::JumpIfFalse, 0);
                    test_fail_jumps.push(jf);
                    // body 紧随（匹配时执行），块作用域使 case 内变量不泄漏
                    self.compile_scoped_block(body)?;
                    // body 结束：跳到 switch 末尾（不贯穿到下一个 case）
                    body_end_jumps.push(self.code.emit_u16(Opcode::Jump, 0));
                }

                // 最后一个 case 的 JumpIfFalse 失败应跳到 default（若有）或 end。
                let default_start = self.code.insts.len() as u16;
                if let Some(jf) = test_fail_jumps.last() {
                    self.code.patch_u16(*jf, default_start);
                }

                // 全部 case 不匹配：default 块（若有），块作用域
                if let Some(db) = default {
                    self.compile_scoped_block(db)?;
                }

                // end：回填所有 body 末尾的 Jump 与 break 跳转
                let end = self.code.insts.len() as u16;
                for j in body_end_jumps {
                    self.code.patch_u16(j, end);
                }
                let lc = self.loops.pop().unwrap();
                for j in lc.break_jumps {
                    self.code.patch_u16(j, end);
                }
                // switch 帧不应有 continue（编译期 continue 已穿透到外层循环）；
                // 若用户在无外层循环的 switch 里写 continue，编译期已报错。

                // 顶层 switch：弹掉栈上保留的待匹配值
                if sw_slot.is_none() {
                    self.code.emit(Opcode::Pop);
                }
            }
            Stmt::Block { stmts, tok } => {
                self.set_line(tok.line);
                // 块作用域：块内声明的变量不泄漏到外层，支持遮蔽。
                self.push_scope(false);
                self.compile_stmts(stmts)?;
                self.pop_scope();
            }
            Stmt::DeclGroup { stmts, tok } => {
                self.set_line(tok.line);
                // 声明组（var/const 分组）：无独立作用域，变量在当前作用域声明。
                // 这与 Block 的区别是必要的——分组内 c = a + b 需要看到同组的 a、b，
                // 且分组声明的变量应在分组外可见（如 return c）。
                self.compile_stmts(stmts)?;
            }
        }
        Ok(())
    }

    fn compile_block(&mut self, block: &Block) -> Result<(), CompileError> {
        self.compile_stmts(&block.stmts)
    }

    /// compile_scoped_block 编译块并引入独立的块作用域（变量块外不可见，支持遮蔽）。
    ///
    /// 用于 if/while/for/switch/裸{} 的 body，使块内声明的变量不泄漏到外层。
    /// for-in 和 try/catch 已自行 push_scope，不调用本方法（避免双重作用域）。
    fn compile_scoped_block(&mut self, block: &Block) -> Result<(), CompileError> {
        self.push_scope(false);
        self.compile_stmts(&block.stmts)?;
        self.pop_scope();
        Ok(())
    }

    // ---- 表达式编译 ----

    fn compile_expr(&mut self, expr: &Expr) -> Result<(), CompileError> {
        match expr {
            Expr::IntLit { value, tok } => {
                self.set_line(tok.line);
                self.emit_const_checked(Value::Int(*value), tok.line)?;
            }
            Expr::FloatLit { value, tok } => {
                self.set_line(tok.line);
                self.emit_const_checked(Value::Float(*value), tok.line)?;
            }
            Expr::StringLit { value, tok } => {
                self.set_line(tok.line);
                self.emit_const_checked(Value::str(value), tok.line)?;
            }
            Expr::InterpStringLit { parts, tok } => {
                self.set_line(tok.line);
                // 编译为逐段求值 + Add 拼接（Add 已支持 string+任意类型 to_str）
                // 策略：先压入空字符串常量作为基准，再逐段 Add，确保结果始终为 string。
                let empty_idx = self.code.add_const(Value::str(""));
                self.code.emit_u16(Opcode::Const, empty_idx as u16);
                for part in parts {
                    match part {
                        InterpPart::Text(t) => {
                            if t.is_empty() { continue; }
                            let idx = self.code.add_const(Value::str(t));
                            self.code.emit_u16(Opcode::Const, idx as u16);
                            self.code.emit(Opcode::Add);
                        }
                        InterpPart::Expr(e) => {
                            self.compile_expr(e)?;
                            self.code.emit(Opcode::Add);
                        }
                    }
                }
                // 栈顶始终为 string（基准空字符串保证了类型）
            }
            Expr::BoolLit { value, tok } => {
                self.set_line(tok.line);
                self.emit_const_checked(Value::Bool(*value), tok.line)?;
            }
            Expr::UndefinedLit { tok } => {
                self.set_line(tok.line);
                self.code.emit(Opcode::Null);
            }
            Expr::Ident { name, tok } => {
                self.set_line(tok.line);
                self.emit_load_var(name);
            }
            Expr::ArrayLit { elems, tok } => {
                self.set_line(tok.line);
                for e in elems {
                    self.compile_expr(e)?;
                }
                self.code.emit_u16(Opcode::BuildArray, elems.len() as u16);
            }
            Expr::MapLit { pairs, tok } => {
                self.set_line(tok.line);
                for (k, v) in pairs {
                    // 键作为字符串常量压栈，值压栈
                    let idx = self.code.add_const(Value::str(k));
                    self.code.emit_u16(Opcode::Const, idx as u16);
                    self.compile_expr(v)?;
                }
                self.code.emit_u16(Opcode::BuildMap, pairs.len() as u16);
            }
            Expr::OrdMapLit { pairs, tok } => {
                self.set_line(tok.line);
                for (k, v) in pairs {
                    let idx = self.code.add_const(Value::str(k));
                    self.code.emit_u16(Opcode::Const, idx as u16);
                    self.compile_expr(v)?;
                }
                self.code.emit_u16(Opcode::BuildOrdMap, pairs.len() as u16);
            }
            // 三元条件表达式 cond ? then : else_（语法糖，编译为跳转）
            //   eval cond          ; [c]
            //   JumpIfFalse L_else ; 弹 c，假则跳 L_else
            //   eval then          ; [t]
            //   Jump L_end
            //   L_else: eval else_ ; [e]
            //   L_end:             ; 结果在栈顶
            Expr::Ternary { cond, then, else_, tok } => {
                self.set_line(tok.line);
                self.compile_expr(cond)?;
                let j_else = self.code.emit_u16(Opcode::JumpIfFalse, 0);
                self.compile_expr(then)?;
                let j_end = self.code.emit_u16(Opcode::Jump, 0);
                let l_else = self.code.insts.len() as u16;
                self.code.patch_u16(j_else, l_else);
                self.compile_expr(else_)?;
                let l_end = self.code.insts.len() as u16;
                self.code.patch_u16(j_end, l_end);
            }
            // 自增自减 ++ / --（前缀返回新值，后缀返回旧值）
            Expr::IncDec { target, op, prefix, tok } => {
                self.set_line(tok.line);
                let prefix = *prefix;
                match target {
                    AssignTarget::Name(name) => {
                        // 简单变量：读-算-写（变量读无副作用，求值两次安全）
                        // 后缀需先 Dup 旧值保留，再算再写；前缀直接算写
                        self.emit_load_var(name);
                        if !prefix {
                            // 后缀：保留旧值副本到栈底
                            // 顺序：load old; push 1; <add|sub>; store var（store 会 pop）
                            // 但要先留 old。用：load old; const 1; op; <new on top>; swap? 无 swap
                            // 改：load old; load old(再读一次); push1; op; store(写新); 留 old
                            self.emit_load_var(name); // [old, old]
                            let one_idx = self.code.add_const(Value::Int(1));
                            self.code.emit_u16(Opcode::Const, one_idx as u16); // [old, old, 1]
                            match op {
                                IncDecOp::Inc => { self.code.emit(Opcode::Add); }
                                IncDecOp::Dec => { self.code.emit(Opcode::Sub); }
                            }
                            // [old, new]
                            self.emit_assign_var(name); // 写 new，pop new -> [old]
                            // 栈留 old（后缀返回旧值）
                        } else {
                            // 前缀：load old; push1; op; dup new; store new; 留 new
                            let one_idx = self.code.add_const(Value::Int(1));
                            self.code.emit_u16(Opcode::Const, one_idx as u16);
                            match op {
                                IncDecOp::Inc => { self.code.emit(Opcode::Add); }
                                IncDecOp::Dec => { self.code.emit(Opcode::Sub); }
                            }
                            self.code.emit(Opcode::Dup); // [new, new]
                            self.emit_assign_var(name); // 写 new，pop -> [new]
                        }
                    }
                    AssignTarget::Index { obj, index } => {
                        // a[i]++：地址只求值一次，用 IncDecIndex
                        self.compile_expr(obj)?;
                        self.compile_expr(index)?;
                        // flag: bit0=op(0=inc,1=dec), bit7=前缀(0)/后缀(1)
                        let flag: u8 = match op {
                            IncDecOp::Inc => if prefix { 0x00 } else { 0x80 },
                            IncDecOp::Dec => if prefix { 0x01 } else { 0x81 },
                        };
                        self.code.emit_u8(Opcode::IncDecIndex, flag);
                    }
                    AssignTarget::Member { obj, name } => {
                        // obj.k++：地址只求值一次，用 IncDecMember
                        self.compile_expr(obj)?;
                        let name_idx = self.add_name_checked(name, tok.line)?;
                        let flag: u8 = match op {
                            IncDecOp::Inc => if prefix { 0x00 } else { 0x80 },
                            IncDecOp::Dec => if prefix { 0x01 } else { 0x81 },
                        };
                        self.code.emit_u16_u8(Opcode::IncDecMember, name_idx as u16, flag);
                    }
                    AssignTarget::Deref { .. } => {
                        return Err(self.err(tok.line, "*p 的 ++/-- 暂不支持，请用 *p = *p + 1"));
                    }
                }
            }
            // 复合赋值 op=（target op= value）
            Expr::CompoundAssign { target, op, value, tok } => {
                self.set_line(tok.line);
                match target {
                    AssignTarget::Name(name) => {
                        // 简单变量：load old; <按 op 处理>; store（返回新值）
                        self.emit_load_var(name);
                        let opcode = binary_op_to_opcode(*op);
                        match opcode {
                            Some(opc) => {
                                // 算术/位运算：load old; eval value; <op>; dup; store
                                self.compile_expr(value)?;
                                self.code.emit(opc);
                                self.code.emit(Opcode::Dup);
                                self.emit_assign_var(name);
                            }
                            None => {
                                // NullCoal(??=)：load old; dup; JumpIfNotUndefined end; pop; eval value; end; dup; store
                                self.code.emit(Opcode::Dup);
                                let j_end = self.code.emit_u16(Opcode::JumpIfNotUndefined, 0);
                                self.code.emit(Opcode::Pop);
                                self.compile_expr(value)?;
                                let end = self.code.insts.len() as u16;
                                self.code.patch_u16(j_end, end);
                                self.code.emit(Opcode::Dup);
                                self.emit_assign_var(name);
                            }
                        }
                    }
                    AssignTarget::Index { obj, index } => {
                        // a[i] op= v：地址只求值一次，用 CompoundIndex
                        // 栈序：[v, obj, idx]
                        self.compile_expr(value)?;
                        self.compile_expr(obj)?;
                        self.compile_expr(index)?;
                        let flag = binary_op_to_flag(*op);
                        self.code.emit_u8(Opcode::CompoundIndex, flag);
                    }
                    AssignTarget::Member { obj, name } => {
                        // obj.k op= v：地址只求值一次，用 CompoundMember
                        // 栈序：[v, obj]
                        self.compile_expr(value)?;
                        self.compile_expr(obj)?;
                        let name_idx = self.add_name_checked(name, tok.line)?;
                        let flag = binary_op_to_flag(*op);
                        self.code.emit_u16_u8(Opcode::CompoundMember, name_idx as u16, flag);
                    }
                    AssignTarget::Deref { .. } => {
                        return Err(self.err(tok.line, "*p 的复合赋值暂不支持，请用 *p = *p + v"));
                    }
                }
            }
            Expr::BinaryExpr { op, left, right, tok } => {
                self.set_line(tok.line);
                match op {
                    BinaryOp::NullCoal => {
                        // 空合并 ?? ：短路编译（与 And/Or 的结构平行）
                        //   eval left          ; [a]
                        //   Dup                ; [a, a]
                        //   JumpIfNotUndefined L_end  ; 弹出顶 a，非 undefined 则跳 L_end，留 [a]
                        //   Pop                ; a 是 undefined，丢弃 -> []
                        //   eval right         ; [b]
                        //   L_end:             ; 结果在栈顶
                        // 关键：判定条件是"是否为 undefined"，与 truthy 无关（0/""/false 视为有效值）。
                        self.compile_expr(left)?;
                        self.code.emit(Opcode::Dup);
                        let j_end = self.code.emit_u16(Opcode::JumpIfNotUndefined, 0);
                        self.code.emit(Opcode::Pop);
                        self.compile_expr(right)?;
                        let end = self.code.insts.len() as u16;
                        self.code.patch_u16(j_end, end);
                    }
                    BinaryOp::And => {
                        // 短路逻辑与，结果规范化为布尔值：
                        //   left 假 → false；left 真时取 right 的真假。
                        // VM 的 JumpIfFalse 会弹出条件值，故每个分支独立压入布尔结果。
                        let true_idx = self.code.add_const(Value::Bool(true));
                        let false_idx = self.code.add_const(Value::Bool(false));
                        self.compile_expr(left)?;
                        let j_false1 = self.code.emit_u16(Opcode::JumpIfFalse, 0);
                        // left 真：求 right，再判真假
                        self.compile_expr(right)?;
                        let j_false2 = self.code.emit_u16(Opcode::JumpIfFalse, 0);
                        // right 真 → 压 true
                        self.code.emit_u16(Opcode::Const, true_idx as u16);
                        let j_end1 = self.code.emit_u16(Opcode::Jump, 0);
                        // 任意一边假 → 压 false
                        let l_false = self.code.insts.len() as u16;
                        self.code.patch_u16(j_false1, l_false);
                        self.code.patch_u16(j_false2, l_false);
                        self.code.emit_u16(Opcode::Const, false_idx as u16);
                        self.code.patch_u16(j_end1, self.code.insts.len() as u16);
                    }
                    BinaryOp::Or => {
                        // 短路逻辑或，结果规范化为布尔值：
                        //   left 真 → true；left 假时取 right 的真假。
                        let true_idx = self.code.add_const(Value::Bool(true));
                        let false_idx = self.code.add_const(Value::Bool(false));
                        self.compile_expr(left)?;
                        let j_true1 = self.code.emit_u16(Opcode::JumpIfTrue, 0);
                        // left 假：求 right，再判真假
                        self.compile_expr(right)?;
                        let j_true2 = self.code.emit_u16(Opcode::JumpIfTrue, 0);
                        // right 假 → 压 false
                        self.code.emit_u16(Opcode::Const, false_idx as u16);
                        let j_end1 = self.code.emit_u16(Opcode::Jump, 0);
                        // 任意一边真 → 压 true
                        let l_true = self.code.insts.len() as u16;
                        self.code.patch_u16(j_true1, l_true);
                        self.code.patch_u16(j_true2, l_true);
                        self.code.emit_u16(Opcode::Const, true_idx as u16);
                        self.code.patch_u16(j_end1, self.code.insts.len() as u16);
                    }
                    _ => {
                        self.compile_expr(left)?;
                        self.compile_expr(right)?;
                        let opcode = match op {
                            BinaryOp::Add => Opcode::Add,
                            BinaryOp::Sub => Opcode::Sub,
                            BinaryOp::Mul => Opcode::Mul,
                            BinaryOp::Div => Opcode::Div,
                            BinaryOp::Mod => Opcode::Mod,
                            BinaryOp::Eq => Opcode::Eq,
                            BinaryOp::Neq => Opcode::Neq,
                            BinaryOp::LT => Opcode::LT,
                            BinaryOp::LE => Opcode::LE,
                            BinaryOp::GT => Opcode::GT,
                            BinaryOp::GE => Opcode::GE,
                            BinaryOp::BitAnd => Opcode::BitAnd,
                            BinaryOp::BitOr => Opcode::BitOr,
                            BinaryOp::BitXor => Opcode::BitXor,
                            BinaryOp::BitShl => Opcode::BitShl,
                            BinaryOp::BitShr => Opcode::BitShr,
                            BinaryOp::And | BinaryOp::Or | BinaryOp::NullCoal => unreachable!(),
                        };
                        self.code.emit(opcode);
                        self.set_line(tok.line);
                    }
                }
            }
            Expr::UnaryExpr { op, operand, tok } => {
                self.set_line(tok.line);
                self.compile_expr(operand)?;
                match op {
                    UnaryOp::Neg => { self.code.emit(Opcode::Neg); }
                    UnaryOp::Not => { self.code.emit(Opcode::Not); }
                    UnaryOp::BitNot => { self.code.emit(Opcode::BitNot); }
                }
            }
            Expr::IndexExpr { obj, index, tok } => {
                self.set_line(tok.line);
                self.compile_expr(obj)?;
                self.compile_expr(index)?;
                self.code.emit(Opcode::IndexGet);
            }
            Expr::SliceExpr { obj, low, high, tok } => {
                // 切片 a[low:high]：栈布局 [obj, low, high]（缺省压 undefined）
                self.set_line(tok.line);
                self.compile_expr(obj)?;
                match low {
                    Some(e) => self.compile_expr(e)?,
                    None => { self.code.emit(Opcode::Null); }
                }
                match high {
                    Some(e) => self.compile_expr(e)?,
                    None => { self.code.emit(Opcode::Null); }
                }
                self.code.emit(Opcode::Slice);
            }
            Expr::MemberExpr { obj, name, tok } => {
                self.set_line(tok.line);
                self.compile_expr(obj)?;
                let idx = self.code.add_name(name);
                self.code.emit_u16(Opcode::GetMember, idx as u16);
            }
            Expr::CallExpr { callee, args, tok } => {
                self.set_line(tok.line);
                // 方法调用检测：callee 是 MemberExpr → obj.name(args)
                if let Expr::MemberExpr { obj, name, .. } = callee.as_ref() {
                    // 参数过多检查（argc 编码为 u8；含隐式 self）
                    if args.len() > 254 {
                        return Err(self.err(tok.line, format!("方法参数过多（{} > 254，含隐式 self）", args.len())));
                    }
                    let name_idx = self.add_name_checked(name, tok.line)?;
                    // 支持 ... 展开参数（obj.m(...arr)）：用 MethodSpreadCall
                    let has_spread = args.iter().any(|a| matches!(a, Expr::Spread { .. }));
                    if has_spread {
                        self.compile_expr(obj)?;
                        let mask = self.compile_spread_args(args, tok.line)?;
                        self.code.emit_u16_u8_u64(Opcode::MethodSpreadCall, name_idx as u16, args.len() as u8, mask);
                        return Ok(());
                    }
                    self.compile_expr(obj)?;
                    for a in args {
                        self.compile_expr(a)?;
                    }
                    self.code.emit_u16_u8(Opcode::MethodCall, name_idx as u16, args.len() as u8);
                    return Ok(());
                }
                // 检测是否有 Spread 参数
                let has_spread = args.iter().any(|a| matches!(a, Expr::Spread { .. }));
                if has_spread {
                    // 带展开的调用：编译 callee + 所有参数（Spread 编译为内部表达式），发 SpreadCall
                    self.compile_expr(callee)?;
                    let mask = self.compile_spread_args(args, tok.line)?;
                    self.code.emit_u8_u64(Opcode::SpreadCall, args.len() as u8, mask);
                    return Ok(());
                }
                // 普通调用
                self.compile_expr(callee)?;
                for a in args {
                    self.compile_expr(a)?;
                }
                if args.len() > 255 {
                    return Err(self.err(tok.line, format!("参数过多（{} > 255）", args.len())));
                }
                self.code.emit_u8(Opcode::Call, args.len() as u8);
            }
            Expr::FuncLit { func, tok } => {
                self.set_line(tok.line);
                let f = self.compile_func_lit(func)?;
                let idx = self.code.add_const(Value::Func(Arc::new(f)));
                self.code.emit_u16(Opcode::Closure, idx as u16);
            }
            Expr::DeclAssign { name, value, tok } => {
                self.set_line(tok.line);
                // 表达式位置的短声明 `name := value`（如 if (x := f()) != undefined）：
                // 当前块内声明新变量；若名字已被 global 绑定则退化为全局赋值。
                // 求值为被赋的值：eval value → Dup → 声明写入（pop 一份）→ 留一份作为结果。
                self.compile_expr(value)?;
                self.code.emit(Opcode::Dup);
                self.emit_decl_assign(name, tok.line)?;
            }
            Expr::Assign { target, value, tok } => {
                self.set_line(tok.line);
                // 编译 value，留栈（赋值表达式求值为被赋的值）
                self.compile_expr(value)?;
                // 复制一份用于赋值（避免消费 value）
                self.code.emit(Opcode::Dup);
                match target {
                    AssignTarget::Name(name) => {
                        // `=` 赋值（不声明）：沿链解析已有名字；落到全局帧的名字
                        // 由运行期 AssignName 严格校验存在（不存在报错）
                        self.emit_assign_var(name);
                    }
                    AssignTarget::Index { obj, index } => {
                        // a[i] = v：栈形如 [..., v, v]
                        // 需要变成 [..., v, a, i, v] 然后 IndexSet（v 留栈）
                        // 实际上 IndexSet 设计为：弹出 v、i、a，再压入 v
                        // 当前栈：[v_dup]（v_dup 用于保留结果）
                        // 重新排列：先存 v_dup 到临时，编译 a 和 i，再压 v_dup，最后 IndexSet
                        // 简化：用栈操作
                        // 当前栈：[..., v_dup]（v 已被 Dup 复制）
                        // 步骤：编译 obj（压 a），编译 index（压 i），交换让 v 在顶
                        // 但栈操作复杂，改用：先编译 obj 和 index，再 Dup value，再 IndexSet
                        // 重新设计：编译 value 后不 Dup，先编译 obj 和 index，再 LoadGlobal value 临时变量
                        // 太复杂。简化：把 v 暂存到栈底，编译 obj/index，再调换顺序
                        // 这里用临时方案：把 v 弹出到临时槽，编译 obj+index，再压 v，IndexSet
                        // 由于难以用临时变量（作用域问题），改用以下顺序：
                        //   eval value -> stack: [v]
                        //   eval obj -> stack: [v, a]
                        //   eval index -> stack: [v, a, i]
                        //   rotate3 -> stack: [a, i, v]  (但无 rotate 指令)
                        // 用最简方案：把 value 留在栈底，编译 obj 和 index 在上面，
                        // 然后 IndexSet 时需要 [a, i, v] 顺序——但当前是 [v, a, i]
                        // 改用：先 Dup value，编译 obj 和 index，Pop+IndexSet
                        // 实际上当前栈 [v_dup]，我们需要 [a, i, v] 顺序
                        // 用以下：Dup value 后 [v, v]，编译 obj [v, v, a]，编译 index [v, v, a, i]
                        // 然后用 IndexSet 时弹出 v, a, i 留下 v
                        // 但 IndexSet 实现的栈顺序需要明确
                        // 设计 IndexSet：弹出 v, i, a，执行 a[i] = v，压入 v
                        // 当前栈 [v, v, a, i]：弹 i [v, v, a]，弹 a [v, v]，弹 v [v]
                        // 执行 a[i] = v，压 v [v]
                        // 最终栈 [v]——正确！
                        // 所以这里需要 Dup value（已 Dup 过一次，再 Dup 一次）
                        // 当前栈：[v_dup]，再编译 obj [v_dup, a]，编译 index [v_dup, a, i]
                        // 但 IndexSet 需要 v 在顶，所以需要换序
                        // 简化：重新设计，不在此处 Dup
                        // 重新写：
                        // 实际上当前代码已经 Dup 过了：栈 [v, v_dup]
                        // 调整策略：把 v_dup 弹出用于 IndexSet，留 v 作为结果
                        // 步骤：v 已压栈并 Dup -> [v, v2]
                        // 编译 obj -> [v, v2, a]
                        // 编译 index -> [v, v2, a, i]
                        // 需要 IndexSet 读取 [a, i, v2] 顺序——但栈是 [v, v2, a, i]
                        // 改 IndexSet 实现：弹出 i, a, v，执行 a[i] = v，不压入（因为 v 已在栈底）
                        // 这样栈 [v, v2, a, i] -> 弹 i -> [v, v2, a] -> 弹 a -> [v, v2] -> 弹 v -> [v] -> 执行
                        // 结果栈 [v]——正确！
                        // 所以 IndexSet 不应压回 v，因为 v 已在栈中
                        // 但这样 Name 赋值的 Dup 就不一致了
                        // 改用统一策略：所有赋值表达式都用：
                        //   eval value -> [v]
                        //   Dup -> [v, v]
                        //   for Name: emit_assign_var (StoreLocal/StoreFree 会 pop 一个 v) -> [v]
                        //   for Index: eval obj -> [v, v, a], eval index -> [v, v, a, i], IndexSet pops i,a,v -> [v]
                        //   for Member: 同 Index
                        // 所以 IndexSet 设计为：弹 i, 弹 a, 弹 v，执行 a[i] = v，不压回
                        self.compile_expr(obj)?;
                        self.compile_expr(index)?;
                        self.code.emit(Opcode::IndexSet);
                    }
                    AssignTarget::Member { obj, name } => {
                        self.compile_expr(obj)?;
                        let idx = self.code.add_name(name);
                        self.code.emit_u16(Opcode::SetMember, idx as u16);
                    }
                    AssignTarget::Deref { expr } => {
                        // *p = v：当前栈 [v, v_dup]
                        // 弹 v_dup（Assign 统一先 Dup 了）
                        self.code.emit(Opcode::Pop);
                        // 再 Dup v 给 SetDeref 用
                        self.code.emit(Opcode::Dup);
                        // 编译 ref 表达式
                        self.compile_expr(expr)?;
                        // 栈：[v, v_copy, ref]
                        // SetDeref：弹 ref 和 v_copy，写入 ref = v_copy，留 v
                        self.code.emit(Opcode::SetDeref);
                    }
                }
            }
            // Spread 不应独立出现（只在 CallExpr 内处理），报错
            Expr::Spread { tok, .. } => {
                return Err(self.err(tok.line, "... 展开只能在函数调用参数中使用"));
            }
            Expr::Ref { expr, tok } => {
                // &expr：编译内部表达式，发 Ref opcode
                self.set_line(tok.line);
                self.compile_expr(expr)?;
                self.code.emit(Opcode::Ref);
            }
            Expr::Deref { expr, tok } => {
                // *expr：编译内部表达式，发 Deref opcode
                self.set_line(tok.line);
                self.compile_expr(expr)?;
                self.code.emit(Opcode::Deref);
            }
        }
        Ok(())
    }
    /// compile_spread_args 编译调用参数（含 ... 展开），返回 spread 掩码。
    ///
    /// 掩码 bit i 表示第 i 个参数是数组展开（u64 掩码，支持最多 64 个参数位置；
    /// 超出报编译错误）。参数已按序压栈，展开由 VM 在调用时执行。
    fn compile_spread_args(&mut self, args: &[Expr], line: u32) -> Result<u64, CompileError> {
        if args.len() > 64 {
            return Err(self.err(line, "含 ... 展开的调用参数位置过多（> 64）"));
        }
        let mut mask: u64 = 0;
        for (i, a) in args.iter().enumerate() {
            match a {
                Expr::Spread { expr, .. } => {
                    self.compile_expr(expr)?;
                    mask |= 1u64 << i;
                }
                other => { self.compile_expr(other)?; }
            }
        }
        Ok(mask)
    }

    /// compile_func_lit 编译函数字面量为 Function 模板。
    ///
    /// 创建子编译器，克隆父作用域链用于 free_vars 解析；编译完成后把克隆链上
    /// 各作用域新增的 free_vars 回补到父链（关键：跨层闭包捕获，如
    /// outer → middle → inner 引用 outer 的变量时，resolve_free 会在克隆链上
    /// 给 middle 补 free_var；不回补则 middle 的 free_sources 缺项，
    /// 运行时 OpClosure 提取 free_vars 会越界或捕获错误变量）。
    fn compile_func_lit(&mut self, func: &FuncLit) -> Result<Function, CompileError> {
        let mut sub = Compiler::new(&self.file, &func.name);
        // 克隆父作用域链，让子编译器能解析 free_vars
        let base_len = self.scopes.len();
        sub.scopes = self.scopes.clone();
        // 子编译器重置 func_local_count（新函数从 0 开始分配 slot）
        sub.func_local_count = 0;

        // 压入本函数作用域
        sub.push_scope(true);
        // 声明参数（占用 slot 0..n-1）；重复参数名报编译错
        for p in &func.params {
            sub.declare_local(p, 0)?;
        }
        // 编译默认参数回填：对每个有默认值的参数，若调用时未传（undefined）则用默认值。
        // 编译为：LoadLocal i; JumpIfNotUndefined skip; <eval default>; StoreLocal i; skip:
        // 默认值表达式可引用前面的参数（已在作用域中声明）和闭包捕获的外层变量。
        for (i, default_expr) in func.defaults.iter().enumerate() {
            if let Some(def) = default_expr {
                let slot = i; // 参数 slot 与 params 索引一致
                sub.code.emit_u16(Opcode::LoadLocal, slot as u16);
                let skip = sub.code.emit_u16(Opcode::JumpIfNotUndefined, 0);
                sub.compile_expr(def)?;
                sub.code.emit_u16(Opcode::StoreLocal, slot as u16);
                sub.code.patch_u16(skip, sub.code.insts.len() as u16);
            }
        }
        // 编译函数体
        sub.compile_block(&func.body)?;
        sub.code.emit(Opcode::ReturnVoid);
        // pop 函数作用域，设置 num_locals 和 free_sources
        let s = sub.pop_scope();
        sub.code.num_locals = sub.func_local_count;
        sub.code.free_sources = s.free_vars.iter().map(|fv| FreeSource {
            is_local: fv.is_local,
            index: fv.index,
        }).collect();

        // 回补：把子编译器（含其嵌套编译的函数）在克隆链各祖先作用域上新增的
        // free_vars 合并回父链。按名字去重；新增项严格追加在克隆项之后，
        // 与父链现有条目的索引保持一致，不影响已编译代码的引用。
        for i in 0..base_len {
            let added: Vec<FreeVarEntry> = sub.scopes[i]
                .free_vars
                .iter()
                .filter(|fv| !self.scopes[i].free_vars.iter().any(|e| e.name == fv.name))
                .cloned()
                .collect();
            self.scopes[i].free_vars.extend(added);
        }

        Ok(Function::new_closure(
            func.name.clone(),
            func.params.clone(),
            Arc::new(sub.code),
            Vec::new(),
            func.variadic,
        ))
    }
}

/// compile 便捷函数：编译程序。
pub fn compile(prog: &Program) -> Result<Code, CompileError> {
    Compiler::compile_program(prog)
}

/// binary_op_to_opcode 将普通二元运算（算术/位运算）映射为 opcode。
/// NullCoal 返回 None（需短路编译，不能简单发 opcode）。
fn binary_op_to_opcode(op: BinaryOp) -> Option<Opcode> {
    match op {
        BinaryOp::Add => Some(Opcode::Add),
        BinaryOp::Sub => Some(Opcode::Sub),
        BinaryOp::Mul => Some(Opcode::Mul),
        BinaryOp::Div => Some(Opcode::Div),
        BinaryOp::Mod => Some(Opcode::Mod),
        BinaryOp::BitAnd => Some(Opcode::BitAnd),
        BinaryOp::BitOr => Some(Opcode::BitOr),
        BinaryOp::BitXor => Some(Opcode::BitXor),
        BinaryOp::BitShl => Some(Opcode::BitShl),
        BinaryOp::BitShr => Some(Opcode::BitShr),
        BinaryOp::NullCoal => None,
        // 比较/逻辑不参与复合赋值，不应到达此处
        _ => None,
    }
}

/// binary_op_to_flag 将复合赋值的运算映射为 flag 字节（低 4 位）。
/// 编码与 vm::compound_op 对应：0=Add 1=Sub 2=Mul 3=Div 4=Mod 5=?? 6=& 7=| 8=^ 9=<< 10=>>
fn binary_op_to_flag(op: BinaryOp) -> u8 {
    match op {
        BinaryOp::Add => 0,
        BinaryOp::Sub => 1,
        BinaryOp::Mul => 2,
        BinaryOp::Div => 3,
        BinaryOp::Mod => 4,
        BinaryOp::NullCoal => 5,
        BinaryOp::BitAnd => 6,
        BinaryOp::BitOr => 7,
        BinaryOp::BitXor => 8,
        BinaryOp::BitShl => 9,
        BinaryOp::BitShr => 10,
        _ => 0,
    }
}
