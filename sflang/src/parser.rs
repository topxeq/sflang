//! parser.rs — 语法分析器
//!
//! 设计要点：
//!   - 递归下降式解析
//!   - 运算符优先级：or < and < 比较 < +- < */ < 一元 < 后缀
//!   - 错误信息包含行号、可能原因（AI 友好）

use crate::ast::*;
use crate::token::{Token, TokenKind};

/// Parser 语法分析器。
pub struct Parser {
    tokens: Vec<Token>,
    pos: usize,
    file: String,
    /// iota_counter 当前 const 分组内的 iota 计数器。
    /// 为 None 表示不在 const 分组内（iota 不可用）。
    iota_counter: Option<i64>,
}

/// ParseError 语法错误。
#[derive(Debug, Clone)]
pub struct ParseError {
    pub msg: String,
    pub line: u32,
}

impl std::fmt::Display for ParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.line, self.msg)
    }
}

impl std::error::Error for ParseError {}

impl Parser {
    pub fn new(tokens: Vec<Token>, file: &str) -> Self {
        Parser { tokens, pos: 0, file: file.to_string(), iota_counter: None }
    }

    pub fn parse(&mut self) -> Result<Program, ParseError> {
        let mut stmts = Vec::new();
        while !self.at_end() {
            while self.check(TokenKind::Semicolon) {
                self.advance();
            }
            if self.at_end() {
                break;
            }
            stmts.push(self.parse_stmt()?);
        }
        Ok(Program { file: self.file.clone(), stmts })
    }

    fn peek(&self) -> &Token {
        // 越界保护：非 tokenize 产物（无 EOF 哨兵）构造的 Parser 不至于 panic
        self.tokens.get(self.pos).unwrap_or_else(|| self.tokens.last().expect("token 流为空"))
    }
    fn peek_at(&self, n: usize) -> &Token {
        let i = self.pos + n;
        if i < self.tokens.len() { &self.tokens[i] } else { self.peek() }
    }
    fn advance(&mut self) -> Token {
        let t = self.tokens[self.pos].clone();
        if !self.at_end() { self.pos += 1; }
        t
    }
    fn check(&self, kind: TokenKind) -> bool { !self.at_end() && self.peek().kind == kind }
    /// check_at 检查偏移 n 处的 token 是否为指定类型。
    fn check_at(&self, n: usize, kind: TokenKind) -> bool { self.peek_at(n).kind == kind }
    fn at_end(&self) -> bool { self.peek().kind == TokenKind::EOF }
    fn match_token(&mut self, kind: TokenKind) -> bool {
        if self.check(kind) { self.advance(); true } else { false }
    }
    /// tok_desc 生成 token 的可读描述（运算符 token 的 value 为空串，回退到类型名）。
    fn tok_desc(t: &Token) -> String {
        if t.value.is_empty() { format!("{:?}", t.kind) } else { t.value.clone() }
    }
    fn expect(&mut self, kind: TokenKind, what: &str) -> Result<Token, ParseError> {
        if self.check(kind) { Ok(self.advance()) } else {
            Err(ParseError {
                msg: format!("期望 {}，但得到 '{}' (可能原因：语法结构不完整)", what, Self::tok_desc(self.peek())),
                line: self.peek().line,
            })
        }
    }
    fn err(&self, msg: impl Into<String>) -> ParseError {
        ParseError { msg: msg.into(), line: self.peek().line }
    }
    /// err_at 在指定行号处报错（用于语句起始 token 处的错误信息）。
    fn err_at(&self, line: u32, msg: impl Into<String>) -> ParseError {
        ParseError { msg: msg.into(), line }
    }

    // ---- 语句 ----

    fn parse_stmt(&mut self) -> Result<Stmt, ParseError> {
        match self.peek().kind {
            TokenKind::Var => {
                if self.check_at(1, TokenKind::LParen) {
                    self.parse_var_group(false)
                } else {
                    self.parse_var_decl()
                }
            }
            TokenKind::Const => {
                if self.check_at(1, TokenKind::LParen) {
                    self.parse_var_group(true)
                } else {
                    self.parse_const_decl()
                }
            }
            TokenKind::Func => {
                if matches!(self.peek_at(1).kind, TokenKind::Ident) {
                    self.parse_func_decl()
                } else {
                    let expr = self.parse_expr()?;
                    self.consume_semicolon();
                    Ok(Stmt::ExprStmt { tok: expr.token().clone(), expr })
                }
            }
            TokenKind::If => self.parse_if(),
            TokenKind::Switch => self.parse_switch(),
            TokenKind::While => self.parse_while(None),
            TokenKind::For => self.parse_for(None),
            TokenKind::Break => {
                let t = self.advance();
                // 支持 break label 形式
                let label = if self.check(TokenKind::Ident) {
                    Some(self.advance().value)
                } else {
                    None
                };
                self.consume_semicolon();
                Ok(Stmt::BreakStmt { tok: t, label })
            }
            TokenKind::Continue => {
                let t = self.advance();
                // 支持 continue label 形式
                let label = if self.check(TokenKind::Ident) {
                    Some(self.advance().value)
                } else {
                    None
                };
                self.consume_semicolon();
                Ok(Stmt::ContinueStmt { tok: t, label })
            }
            TokenKind::Return => self.parse_return(),
            TokenKind::Try => self.parse_try(),
            TokenKind::Defer => self.parse_defer(),
            TokenKind::Run => self.parse_run(),
            TokenKind::Throw => self.parse_throw(),
            TokenKind::Import => self.parse_import(),
            TokenKind::Global => self.parse_global_decl(),
            TokenKind::LBrace => {
                let b = self.parse_block()?;
                Ok(Stmt::Block { tok: b.tok.clone(), stmts: b.stmts })
            }
            // label: for/while { ... } — 带标签的循环
            TokenKind::Ident if self.peek_at(1).kind == TokenKind::Colon
                && matches!(self.peek_at(2).kind, TokenKind::For | TokenKind::While) =>
            {
                let label = self.advance().value;
                self.advance(); // 消费 ':'
                let kind = self.peek().kind;
                match kind {
                    TokenKind::While => self.parse_while(Some(label)),
                    TokenKind::For => self.parse_for(Some(label)),
                    _ => unreachable!(),
                }
            }
            // 短声明语句 name := expr：当前块内声明新变量（等价 var name = expr）。
            // 注意这与表达式位置的 := （Expr::DeclAssign）不同：语句位置直接按声明处理。
            TokenKind::Ident if self.peek_at(1).kind == TokenKind::ColonAssign => {
                self.parse_simple_stmt()
            }
            _ => {
                let expr = self.parse_expr()?;
                self.consume_semicolon();
                Ok(Stmt::ExprStmt { tok: expr.token().clone(), expr })
            }
        }
    }

    fn consume_semicolon(&mut self) { self.match_token(TokenKind::Semicolon); }

    fn parse_block(&mut self) -> Result<Block, ParseError> {
        let tok = self.expect(TokenKind::LBrace, "'{'")?;
        let mut stmts = Vec::new();
        while !self.check(TokenKind::RBrace) && !self.at_end() {
            while self.match_token(TokenKind::Semicolon) {}
            if self.check(TokenKind::RBrace) { break; }
            stmts.push(self.parse_stmt()?);
        }
        self.expect(TokenKind::RBrace, "'}'")?;
        Ok(Block { tok, stmts })
    }

    fn parse_var_decl(&mut self) -> Result<Stmt, ParseError> {
        let tok = self.advance();
        let name = self.expect(TokenKind::Ident, "变量名")?.value;
        let value = if self.match_token(TokenKind::Assign) { Some(self.parse_expr()?) } else { None };
        self.consume_semicolon();
        Ok(Stmt::VarDecl { tok, name, value })
    }

    fn parse_const_decl(&mut self) -> Result<Stmt, ParseError> {
        let tok = self.advance();
        let name = self.expect(TokenKind::Ident, "常量名")?.value;
        self.expect(TokenKind::Assign, "'=' (const 必须有初始值)")?;
        let value = self.parse_expr()?;
        self.consume_semicolon();
        Ok(Stmt::VarDecl { tok, name, value: Some(value) })
    }

    /// parse_global_decl 解析 `global` 声明语句：`global x` 或 `global x, y, z`。
    ///
    /// 语义：在当前块内把名字绑定为对全局帧变量的引用（已有则幂等引用，
    /// 没有则创建，值为 undefined）。不支持初始化值——赋值用普通 `=`。
    fn parse_global_decl(&mut self) -> Result<Stmt, ParseError> {
        let tok = self.advance(); // 消费 global
        let mut names = Vec::new();
        loop {
            let name = self.expect(TokenKind::Ident, "变量名 (global 声明只接受名字列表，不支持初始化值；赋值请用普通 '=')")?.value;
            names.push(name);
            if !self.match_token(TokenKind::Comma) {
                break;
            }
        }
        self.consume_semicolon();
        Ok(Stmt::GlobalDecl { tok, names })
    }

    /// parse_var_group 解析 var (...) / const (...) 分组声明。
    ///
    /// 语法：
    ///   var ( name = expr; name = expr; ... )
    ///   var ( name, name )                  // 纯声明（值为 undefined），兼容 charlang
    ///   var ( name = expr, name = expr )    // 逗号分隔的单行写法
    ///   const ( name = expr; name; ... )    // const 分组内支持 iota 和省略表达式
    ///
    /// is_const=true 时启用 iota 计数器和省略表达式复用（Go 风格）。
    /// 展开为 Block 包含多个 VarDecl。
    fn parse_var_group(&mut self, is_const: bool) -> Result<Stmt, ParseError> {
        let tok = self.advance(); // 消费 var/const
        self.expect(TokenKind::LParen, "'(' (分组声明)")?;

        let mut stmts = Vec::new();
        // const 分组启用 iota 计数器
        let prev_iota = self.iota_counter;
        if is_const {
            self.iota_counter = Some(0);
        }

        // 记录上一个 const 声明的表达式（用于省略 = expr 时复用）
        let mut last_expr: Option<Expr> = None;

        while !self.check(TokenKind::RParen) && !self.at_end() {
            // 跳过空语句（单个分号）
            if self.match_token(TokenKind::Semicolon) { continue; }

            let name_tok = self.expect(TokenKind::Ident, "变量名")?;
            let name = name_tok.value.clone();
            let tok_for_stmt = name_tok.clone();

            let value = if self.match_token(TokenKind::Assign) {
                let e = self.parse_expr()?;
                last_expr = Some(e.clone());
                Some(e)
            } else if is_const {
                // const 分组内省略 = expr：沿用上一个表达式
                if let Some(e) = &last_expr {
                    Some(e.clone())
                } else {
                    return Err(self.err("const 分组内第一个声明必须有初始值"));
                }
            } else {
                // var 分组内可以无初始值
                None
            };

            stmts.push(Stmt::VarDecl { tok: tok_for_stmt, name, value });

            // const 分组内 iota 递增
            if is_const {
                if let Some(c) = &mut self.iota_counter {
                    *c += 1;
                }
            }

            // 分隔符：分号或逗号（var (a, b) 纯声明与 var (a = 1, b = 2) 单行写法；
            // Sflang 中换行不产生 token，多行写法也可省略分隔符直接换行）
            if !self.check(TokenKind::RParen) {
                self.match_token(TokenKind::Semicolon);
                self.match_token(TokenKind::Comma);
            }
        }

        self.iota_counter = prev_iota;
        self.expect(TokenKind::RParen, "')'")?;
        self.consume_semicolon();

        Ok(Stmt::DeclGroup { tok, stmts })
    }

    fn parse_func_decl(&mut self) -> Result<Stmt, ParseError> {
        let tok = self.advance();
        let name = self.expect(TokenKind::Ident, "函数名")?.value;
        let func = self.parse_func_lit_body(tok, Some(name))?;
        Ok(Stmt::FuncDecl { tok: func.tok.clone(), func })
    }

    fn parse_func_lit_body(&mut self, tok: Token, name: Option<String>) -> Result<FuncLit, ParseError> {
        self.expect(TokenKind::LParen, "'(' (函数参数列表)")?;
        let mut params = Vec::new();
        let mut defaults = Vec::new();
        let mut variadic = false;
        while !self.check(TokenKind::RParen) {
            if self.match_token(TokenKind::Ellipsis) {
                if variadic {
                    return Err(self.err("参数列表中 ...rest 只能出现一次且必须在末尾"));
                }
                variadic = true;
            }
            if variadic && self.check(TokenKind::RParen) {
                return Err(self.err("... 后必须有参数名 (可能原因：写成 func(...args) 形式)"));
            }
            let p = self.expect(TokenKind::Ident, "参数名")?.value;
            params.push(p.clone());
            if self.match_token(TokenKind::Assign) {
                if variadic {
                    return Err(self.err("...rest 参数不能带默认值"));
                }
                defaults.push(Some(self.parse_expr()?));
            } else {
                defaults.push(None);
            }
            if !self.match_token(TokenKind::Comma) { break; }
            if variadic {
                return Err(self.err("...rest 参数必须是参数列表的最后一项"));
            }
        }
        self.expect(TokenKind::RParen, "')'")?;
        let body = self.parse_block()?;
        Ok(FuncLit { tok, name: name.unwrap_or_default(), params, defaults, variadic, body })
    }

    fn parse_if(&mut self) -> Result<Stmt, ParseError> {
        let tok = self.advance();
        let cond = self.parse_expr()?;
        let then = self.parse_block()?;
        let mut elif_conds = Vec::new();
        let mut elif_bodies = Vec::new();
        let mut else_block = None;
        while self.check(TokenKind::Elif) {
            self.advance();
            elif_conds.push(self.parse_expr()?);
            elif_bodies.push(self.parse_block()?);
        }
        if self.check(TokenKind::Else) {
            self.advance();
            if self.check(TokenKind::If) {
                let inner = self.parse_if()?;
                else_block = Some(Block { tok: tok.clone(), stmts: vec![inner] });
            } else {
                else_block = Some(self.parse_block()?);
            }
        }
        Ok(Stmt::IfStmt { tok, cond, then, elif_conds, elif_bodies, else_block })
    }

    /// parse_switch 解析 switch 语句。
    ///
    /// 语法：
    ///   switch 值 {
    ///       case 值1 { ... }
    ///       case 值2 { ... }
    ///       default { ... }     // 可选，最多一个
    ///   }
    ///
    /// 语义：等值匹配（==），命中即执行对应块并跳出（不贯穿）；default 可选。
    fn parse_switch(&mut self) -> Result<Stmt, ParseError> {
        let tok = self.advance(); // 消费 switch
        let value = self.parse_expr()?;
        self.expect(TokenKind::LBrace, "'{'")?;

        let mut cases: Vec<(Expr, Block)> = Vec::new();
        let mut default: Option<Block> = None;

        while !self.check(TokenKind::RBrace) && !self.at_end() {
            // 跳过空语句分隔
            while self.match_token(TokenKind::Semicolon) {}
            if self.check(TokenKind::RBrace) { break; }

            if self.check(TokenKind::Case) {
                self.advance(); // 消费 case
                let case_val = self.parse_expr()?;
                let body = self.parse_block()?;
                cases.push((case_val, body));
            } else if self.check(TokenKind::Default) {
                if default.is_some() {
                    return Err(self.err(
                        "switch 中 default 只能出现一次 (可能原因：重复的 default 块)",
                    ));
                }
                self.advance(); // 消费 default
                default = Some(self.parse_block()?);
            } else {
                return Err(ParseError {
                    msg: format!(
                        "switch 体内期望 'case' 或 'default'，但得到 '{}' (可能原因：case/default 关键字缺失或块未用 {{}} 包裹)",
                        self.peek().value
                    ),
                    line: self.peek().line,
                });
            }
        }
        self.expect(TokenKind::RBrace, "'}'")?;
        Ok(Stmt::SwitchStmt { tok, value, cases, default })
    }

    fn parse_while(&mut self, label: Option<String>) -> Result<Stmt, ParseError> {
        let tok = self.advance();
        let cond = self.parse_expr()?;
        let body = self.parse_block()?;
        Ok(Stmt::WhileStmt { tok, label, cond, body })
    }

    fn parse_for(&mut self, label: Option<String>) -> Result<Stmt, ParseError> {
        let tok = self.advance();
        // for-in: for v in iter / for i, v in iter
        if self.check(TokenKind::Ident) && self.peek_at(1).kind == TokenKind::In {
            let var = self.advance().value;
            self.advance();
            let iter = self.parse_expr()?;
            let body = self.parse_block()?;
            return Ok(Stmt::ForInStmt { tok, label, index_var: None, var, iter, body });
        }
        if self.check(TokenKind::Ident) && self.peek_at(1).kind == TokenKind::Comma
            && self.peek_at(2).kind == TokenKind::Ident && self.peek_at(3).kind == TokenKind::In
        {
            let idx = self.advance().value;
            self.advance();
            let var = self.advance().value;
            self.advance();
            let iter = self.parse_expr()?;
            let body = self.parse_block()?;
            return Ok(Stmt::ForInStmt { tok, label, index_var: Some(idx), var, iter, body });
        }
        // C 风格 for (init; cond; post) 或 Go 风格 for cond { / for {
        let has_paren = self.match_token(TokenKind::LParen);

        // Go 风格：for { ... }（无限循环，无括号且直接是 {）
        if !has_paren && self.check(TokenKind::LBrace) {
            let body = self.parse_block()?;
            return Ok(Stmt::ForStmt { tok, label, init: None, cond: None, post: None, body });
        }

        // 判断是 Go 风格 for cond { 还是 C 风格 for init; cond; post
        // 策略：通过扫描 token 判断是否含分号（C 风格有分号，Go 风格无）
        if !has_paren {
            // 扫描到匹配的 { 或遇到 ; 为止
            let mut has_semi = false;
            let mut depth = 0i32;
            let mut i = 0;
            loop {
                let t = self.peek_at(i);
                match t.kind {
                    TokenKind::EOF => break,
                    TokenKind::LBrace if depth == 0 => break,
                    TokenKind::LParen | TokenKind::LBracket => depth += 1,
                    TokenKind::RParen | TokenKind::RBracket => depth -= 1,
                    TokenKind::Semicolon if depth == 0 => { has_semi = true; break; }
                    _ => {}
                }
                i += 1;
            }
            if !has_semi {
                // Go 风格 for cond {
                let cond = self.parse_expr()?;
                let body = self.parse_block()?;
                return Ok(Stmt::ForStmt { tok, label, init: None, cond: Some(cond), post: None, body });
            }
            // 有分号：当作 C 风格 for init; cond; post（无括号形式）
        }

        // C 风格 for (init; cond; post)
        let init = if !self.check(TokenKind::Semicolon) {
            // parse_simple_stmt 的 var/const/:= 分支会顺带消费 init 后的 ";"，
            // 普通表达式分支不消费——这里统一补消费（已消费则无事发生），
            // 修复 for (i = 0; ...) 类普通表达式初始化的分号错位。
            let s = self.parse_simple_stmt()?;
            self.match_token(TokenKind::Semicolon);
            Some(Box::new(s))
        } else {
            // init 为空，手动消费第一个 ;
            if has_paren { self.expect(TokenKind::Semicolon, "';'")?; } else { self.match_token(TokenKind::Semicolon); }
            None
        };
        let cond = if !self.check(TokenKind::Semicolon) { Some(self.parse_expr()?) } else { None };
        self.expect(TokenKind::Semicolon, "';'")?;
        let post = if (has_paren && !self.check(TokenKind::RParen)) || (!has_paren && !self.check(TokenKind::LBrace)) {
            Some(Box::new(self.parse_simple_stmt()?))
        } else { None };
        if has_paren { self.expect(TokenKind::RParen, "')'")?; }
        let body = self.parse_block()?;
        Ok(Stmt::ForStmt { tok, label, init, cond, post, body })
    }

    fn parse_simple_stmt(&mut self) -> Result<Stmt, ParseError> {
        match self.peek().kind {
            TokenKind::Var => self.parse_var_decl(),
            TokenKind::Const => self.parse_const_decl(),
            TokenKind::Ident if self.peek_at(1).kind == TokenKind::ColonAssign => {
                // name := expr 作为语句（for 初始化等）
                // 短声明语句（DeclAssign）：名字已被 global 绑定时退化为全局赋值
                let name = self.advance().value;
                let tok = self.advance();
                let value = self.parse_expr()?;
                self.consume_semicolon();
                Ok(Stmt::DeclAssign { tok, name, value })
            }
            _ => {
                let expr = self.parse_expr()?;
                Ok(Stmt::ExprStmt { tok: expr.token().clone(), expr })
            }
        }
    }

    fn parse_return(&mut self) -> Result<Stmt, ParseError> {
        let tok = self.advance();
        let value = if self.check(TokenKind::Semicolon) || self.check(TokenKind::RBrace) || self.at_end() {
            None
        } else {
            Some(self.parse_expr()?)
        };
        self.consume_semicolon();
        Ok(Stmt::ReturnStmt { tok, value })
    }

    fn parse_try(&mut self) -> Result<Stmt, ParseError> {
        let tok = self.advance();
        let try_block = self.parse_block()?;
        let mut catch_var = None;
        let mut catch_block = None;
        let mut finally_block = None;
        if self.check(TokenKind::Catch) {
            self.advance();
            if self.match_token(TokenKind::LParen) {
                catch_var = Some(self.expect(TokenKind::Ident, "catch 变量名")?.value);
                self.expect(TokenKind::RParen, "')'")?;
            }
            catch_block = Some(self.parse_block()?);
        }
        if self.check(TokenKind::Finally) {
            self.advance();
            finally_block = Some(self.parse_block()?);
        }
        // 裸 try（既无 catch 也无 finally）没有处理意义且会静默吞异常，直接拒绝
        if catch_block.is_none() && finally_block.is_none() {
            return Err(self.err_at(tok.line,
                "try 后必须有 catch 或 finally 块 (可能原因：漏写了 catch/finally，或块的花括号不匹配)"));
        }
        Ok(Stmt::TryStmt { tok, try_block, catch_var, catch_block, finally_block })
    }

    fn parse_defer(&mut self) -> Result<Stmt, ParseError> {
        let tok = self.advance();
        let call = self.parse_expr()?;
        match &call {
            Expr::CallExpr { .. } => {}
            _ => return Err(self.err("defer 后必须是函数调用")),
        }
        Ok(Stmt::DeferStmt { tok, call })
    }

    fn parse_run(&mut self) -> Result<Stmt, ParseError> {
        let tok = self.advance();
        let call = self.parse_expr()?;
        match &call {
            Expr::CallExpr { .. } => {}
            _ => return Err(self.err("run 后必须是函数调用")),
        }
        Ok(Stmt::RunStmt { tok, call })
    }

    fn parse_throw(&mut self) -> Result<Stmt, ParseError> {
        let tok = self.advance();
        let expr = self.parse_expr()?;
        self.consume_semicolon();
        Ok(Stmt::ThrowStmt { tok, expr })
    }

    /// parse_import 解析 import 语句：`import "path"`。
    ///
    /// path 必须是字符串字面量（普通字符串或 raw string）。
    /// 加载并执行目标脚本，其顶层 var/func 合并到当前全局环境。
    fn parse_import(&mut self) -> Result<Stmt, ParseError> {
        let tok = self.advance();
        // raw string 同样接受（Windows 路径 `C:\lib.sf` 无需转义）
        let path_tok = if self.check(TokenKind::String) || self.check(TokenKind::RawString) {
            self.advance()
        } else {
            return Err(self.err("import 后必须是字符串路径 (可能原因：路径需用双引号或反引号 raw string 括起)"));
        };
        self.consume_semicolon();
        Ok(Stmt::ImportStmt { tok, path: path_tok.value })
    }

    // ---- 表达式（按优先级） ----

    fn parse_expr(&mut self) -> Result<Expr, ParseError> { self.parse_assign() }

    fn parse_assign(&mut self) -> Result<Expr, ParseError> {
        // 短变量声明 name := expr（表达式位置，如 if (x := f()) != undefined）。
        // 语义为"在当前块内声明新变量"（DeclAssign 节点），与普通赋值 `=` 分离。
        if let TokenKind::Ident = self.peek().kind {
            if self.peek_at(1).kind == TokenKind::ColonAssign {
                let name = self.advance().value;
                let tok = self.advance();  // 消费 :=
                let value = self.parse_assign()?;
                return Ok(Expr::DeclAssign {
                    tok,
                    name,
                    value: Box::new(value),
                });
            }
        }
        let expr = self.parse_ternary()?;
        // 普通赋值
        if self.check(TokenKind::Assign) {
            let tok = self.advance();
            let value = self.parse_assign()?;
            let target = expr_to_target(expr)
                .ok_or_else(|| self.err("无效的赋值目标 (可能原因：= 左侧必须是变量/索引/成员；对字面量或表达式赋值没有意义)"))?;
            return Ok(Expr::Assign { tok, target, value: Box::new(value) });
        }
        // 复合赋值 op= （+= -= *= /= %= ??= &= |= ^= <<= >>=）
        if let Some(op) = compound_assign_op(self.peek().kind) {
            let tok = self.advance();
            let value = self.parse_assign()?;
            let target = expr_to_target(expr)
                .ok_or_else(|| self.err("无效的复合赋值目标 (可能原因：op= 左侧必须是变量/索引/成员)"))?;
            return Ok(Expr::CompoundAssign { tok, target, op, value: Box::new(value) });
        }
        Ok(expr)
    }

    /// parse_ternary 解析三元条件表达式 `cond ? then : else`（右结合）。
    ///
    /// 优先级介于赋值与空合并之间（对齐 C/JS：三元优先级低于 ??）。
    /// then 分支用 parse_assign 解析（允许 `c ? x = 1 : y`，虽然不常见）；
    /// else 分支递归 parse_ternary，实现链式 `a?b:c?d:e` → `a?b:(c?d:e)`。
    /// then 内部遇到 `:` 自然停止（parse_assign 不消费 Colon），由本方法 expect 消费。
    fn parse_ternary(&mut self) -> Result<Expr, ParseError> {
        let cond = self.parse_nullcoal()?;
        if self.check(TokenKind::Question) {
            let tok = self.advance();
            let then = self.parse_assign()?;
            self.expect(TokenKind::Colon, "':' (三元运算符的 else 分支)")?;
            let else_ = self.parse_ternary()?;
            return Ok(Expr::Ternary {
                tok,
                cond: Box::new(cond),
                then: Box::new(then),
                else_: Box::new(else_),
            });
        }
        Ok(cond)
    }

    /// parse_nullcoal 解析空合并表达式 `a ?? b ?? c`（左结合）。
    ///
    /// 优先级低于 or、高于赋值。左操作数由 parse_or 解析，右侧递归 parse_or。
    fn parse_nullcoal(&mut self) -> Result<Expr, ParseError> {
        let mut left = self.parse_or()?;
        while self.check(TokenKind::NullCoal) {
            let tok = self.advance();
            let right = self.parse_or()?;
            left = Expr::BinaryExpr { tok, op: BinaryOp::NullCoal, left: Box::new(left), right: Box::new(right) };
        }
        Ok(left)
    }

    fn parse_or(&mut self) -> Result<Expr, ParseError> {
        let mut left = self.parse_and()?;
        while self.check(TokenKind::OrOr) {
            let tok = self.advance();
            let right = self.parse_and()?;
            left = Expr::BinaryExpr { tok, op: BinaryOp::Or, left: Box::new(left), right: Box::new(right) };
        }
        Ok(left)
    }

    fn parse_and(&mut self) -> Result<Expr, ParseError> {
        let mut left = self.parse_bitor()?;
        while self.check(TokenKind::AndAnd) {
            let tok = self.advance();
            let right = self.parse_bitor()?;
            left = Expr::BinaryExpr { tok, op: BinaryOp::And, left: Box::new(left), right: Box::new(right) };
        }
        Ok(left)
    }

    /// parse_bitor 按位或 |（优先级低于 and，对齐 C）。
    fn parse_bitor(&mut self) -> Result<Expr, ParseError> {
        let mut left = self.parse_bitxor()?;
        while self.check(TokenKind::Pipe) {
            let tok = self.advance();
            let right = self.parse_bitxor()?;
            left = Expr::BinaryExpr { tok, op: BinaryOp::BitOr, left: Box::new(left), right: Box::new(right) };
        }
        Ok(left)
    }

    /// parse_bitxor 按位异或 ^。
    fn parse_bitxor(&mut self) -> Result<Expr, ParseError> {
        let mut left = self.parse_bitand()?;
        while self.check(TokenKind::Caret) {
            let tok = self.advance();
            let right = self.parse_bitand()?;
            left = Expr::BinaryExpr { tok, op: BinaryOp::BitXor, left: Box::new(left), right: Box::new(right) };
        }
        Ok(left)
    }

    /// parse_bitand 按位与 &（优先级高于 ^ 和 |，但低于比较，对齐 C）。
    fn parse_bitand(&mut self) -> Result<Expr, ParseError> {
        let mut left = self.parse_equality()?;
        while self.check(TokenKind::Amp) {
            let tok = self.advance();
            let right = self.parse_equality()?;
            left = Expr::BinaryExpr { tok, op: BinaryOp::BitAnd, left: Box::new(left), right: Box::new(right) };
        }
        Ok(left)
    }

    fn parse_equality(&mut self) -> Result<Expr, ParseError> {
        let mut left = self.parse_comparison()?;
        loop {
            let op = match self.peek().kind {
                TokenKind::Eq => BinaryOp::Eq,
                TokenKind::Neq => BinaryOp::Neq,
                _ => break,
            };
            let tok = self.advance();
            let right = self.parse_comparison()?;
            left = Expr::BinaryExpr { tok, op, left: Box::new(left), right: Box::new(right) };
        }
        Ok(left)
    }

    fn parse_comparison(&mut self) -> Result<Expr, ParseError> {
        let mut left = self.parse_shift()?;
        loop {
            let op = match self.peek().kind {
                TokenKind::LT => BinaryOp::LT,
                TokenKind::LE => BinaryOp::LE,
                TokenKind::GT => BinaryOp::GT,
                TokenKind::GE => BinaryOp::GE,
                _ => break,
            };
            let tok = self.advance();
            let right = self.parse_shift()?;
            left = Expr::BinaryExpr { tok, op, left: Box::new(left), right: Box::new(right) };
        }
        Ok(left)
    }

    /// parse_shift 移位 << >>（优先级低于比较、高于加减，对齐 C）。
    fn parse_shift(&mut self) -> Result<Expr, ParseError> {
        let mut left = self.parse_additive()?;
        loop {
            let op = match self.peek().kind {
                TokenKind::Shl => BinaryOp::BitShl,
                TokenKind::Shr => BinaryOp::BitShr,
                _ => break,
            };
            let tok = self.advance();
            let right = self.parse_additive()?;
            left = Expr::BinaryExpr { tok, op, left: Box::new(left), right: Box::new(right) };
        }
        Ok(left)
    }

    fn parse_additive(&mut self) -> Result<Expr, ParseError> {
        let mut left = self.parse_multiplicative()?;
        loop {
            let op = match self.peek().kind {
                TokenKind::Plus => BinaryOp::Add,
                TokenKind::Minus => BinaryOp::Sub,
                _ => break,
            };
            let tok = self.advance();
            let right = self.parse_multiplicative()?;
            left = Expr::BinaryExpr { tok, op, left: Box::new(left), right: Box::new(right) };
        }
        Ok(left)
    }

    fn parse_multiplicative(&mut self) -> Result<Expr, ParseError> {
        let mut left = self.parse_unary()?;
        loop {
            let op = match self.peek().kind {
                TokenKind::Star => BinaryOp::Mul,
                TokenKind::Slash => BinaryOp::Div,
                TokenKind::Percent => BinaryOp::Mod,
                _ => break,
            };
            let tok = self.advance();
            let right = self.parse_unary()?;
            left = Expr::BinaryExpr { tok, op, left: Box::new(left), right: Box::new(right) };
        }
        Ok(left)
    }

    fn parse_unary(&mut self) -> Result<Expr, ParseError> {
        match self.peek().kind {
            TokenKind::Minus => {
                let tok = self.advance();
                // 特判 -9223372036854775808（i64::MIN）：字面量本身超出 i64 正数范围，
                // 直接按 u64 解析会失败，这里折叠为 IntLit(i64::MIN)
                {
                    let next = self.peek().clone();
                    if next.kind == TokenKind::Int {
                        let cleaned: String = next.value.chars().filter(|c| *c != '_').collect();
                        if cleaned == "9223372036854775808" {
                            self.advance();
                            return Ok(Expr::IntLit { tok, value: i64::MIN });
                        }
                    }
                }
                let operand = self.parse_unary()?;
                Ok(Expr::UnaryExpr { tok, op: UnaryOp::Neg, operand: Box::new(operand) })
            }
            TokenKind::Not => {
                let tok = self.advance();
                let operand = self.parse_unary()?;
                Ok(Expr::UnaryExpr { tok, op: UnaryOp::Not, operand: Box::new(operand) })
            }
            TokenKind::Tilde => {
                let tok = self.advance();
                let operand = self.parse_unary()?;
                Ok(Expr::UnaryExpr { tok, op: UnaryOp::BitNot, operand: Box::new(operand) })
            }
            // 前缀 ++ / --
            TokenKind::Plus2 => {
                let tok = self.advance();
                let operand = self.parse_unary()?;
                let target = expr_to_target(operand)
                    .ok_or_else(|| self.err("++ 的目标必须是变量/索引/成员 (可能原因：对字面量或表达式自增没有意义)"))?;
                Ok(Expr::IncDec { tok, target, op: IncDecOp::Inc, prefix: true })
            }
            TokenKind::Minus2 => {
                let tok = self.advance();
                let operand = self.parse_unary()?;
                let target = expr_to_target(operand)
                    .ok_or_else(|| self.err("-- 的目标必须是变量/索引/成员 (可能原因：对字面量或表达式自减没有意义)"))?;
                Ok(Expr::IncDec { tok, target, op: IncDecOp::Dec, prefix: true })
            }
            _ => self.parse_postfix(),
        }
    }

    fn parse_postfix(&mut self) -> Result<Expr, ParseError> {
        let mut expr = self.parse_primary()?;
        loop {
            match self.peek().kind {
                TokenKind::LParen => {
                    let tok = self.advance();
                    let mut args = Vec::new();
                    while !self.check(TokenKind::RParen) {
                        // 支持 ...arr 前缀展开调用
                        if self.check(TokenKind::Ellipsis) {
                            let spread_tok = self.advance();
                            let inner = self.parse_expr()?;
                            args.push(Expr::Spread { tok: spread_tok, expr: Box::new(inner) });
                        } else {
                            let e = self.parse_expr()?;
                            // 支持 arr... 尾缀展开调用（与 ...arr 等价，兼容两种书写习惯）
                            if self.check(TokenKind::Ellipsis) {
                                let spread_tok = self.advance();
                                args.push(Expr::Spread { tok: spread_tok, expr: Box::new(e) });
                            } else {
                                args.push(e);
                            }
                        }
                        if !self.match_token(TokenKind::Comma) { break; }
                    }
                    self.expect(TokenKind::RParen, "')'")?;
                    expr = Expr::CallExpr { tok, callee: Box::new(expr), args };
                }
                TokenKind::LBracket => {
                    let tok = self.advance();
                    // 区分切片 [low:high] 与单索引 [index]：
                    //   紧跟 : → 切片，low=None
                    //   解析表达式后遇 : → 切片，low=Some
                    //   解析表达式后遇 ] → 单索引
                    if self.check(TokenKind::Colon) {
                        // [:high] 或 [:]
                        self.advance(); // 消费 :
                        let high = if self.check(TokenKind::RBracket) {
                            None
                        } else {
                            Some(Box::new(self.parse_expr()?))
                        };
                        self.expect(TokenKind::RBracket, "']'")?;
                        expr = Expr::SliceExpr {
                            tok,
                            obj: Box::new(expr),
                            low: None,
                            high,
                        };
                    } else {
                        let first = self.parse_expr()?;
                        if self.check(TokenKind::Colon) {
                            // [low:high] 或 [low:]
                            self.advance(); // 消费 :
                            let high = if self.check(TokenKind::RBracket) {
                                None
                            } else {
                                Some(Box::new(self.parse_expr()?))
                            };
                            self.expect(TokenKind::RBracket, "']'")?;
                            expr = Expr::SliceExpr {
                                tok,
                                obj: Box::new(expr),
                                low: Some(Box::new(first)),
                                high,
                            };
                        } else {
                            // 单索引 [index]
                            self.expect(TokenKind::RBracket, "']'")?;
                            expr = Expr::IndexExpr {
                                tok,
                                obj: Box::new(expr),
                                index: Box::new(first),
                            };
                        }
                    }
                }
                TokenKind::Dot => {
                    let tok = self.advance();
                    let name = self.expect(TokenKind::Ident, "成员名")?.value;
                    expr = Expr::MemberExpr { tok, obj: Box::new(expr), name };
                }
                // 后缀 ++ / --（返回旧值）
                TokenKind::Plus2 => {
                    let tok = self.advance();
                    let target = expr_to_target(expr)
                        .ok_or_else(|| self.err("++ 的目标必须是变量/索引/成员 (可能原因：对字面量或表达式自增没有意义)"))?;
                    expr = Expr::IncDec { tok, target, op: IncDecOp::Inc, prefix: false };
                }
                TokenKind::Minus2 => {
                    let tok = self.advance();
                    let target = expr_to_target(expr)
                        .ok_or_else(|| self.err("-- 的目标必须是变量/索引/成员 (可能原因：对字面量或表达式自减没有意义)"))?;
                    expr = Expr::IncDec { tok, target, op: IncDecOp::Dec, prefix: false };
                }
                _ => break,
            }
        }
        Ok(expr)
    }

    fn parse_primary(&mut self) -> Result<Expr, ParseError> {
        let tok = self.peek().clone();
        match tok.kind {
            TokenKind::Int => {
                self.advance();
                let value = parse_int_literal(&tok.value).map_err(|_| ParseError {
                    msg: format!("invalid integer literal: {} (可能原因：数值超出 i64 范围)", tok.value),
                    line: tok.line,
                })?;
                Ok(Expr::IntLit { tok, value })
            }
            TokenKind::Float => {
                self.advance();
                // 剔除下划线分隔符（如 1_000.5）
                let cleaned: String = tok.value.chars().filter(|c| *c != '_').collect();
                let value = cleaned.parse::<f64>().map_err(|_| ParseError {
                    msg: format!("invalid float literal: {}", tok.value), line: tok.line,
                })?;
                Ok(Expr::FloatLit { tok, value })
            }
            TokenKind::String | TokenKind::RawString => {
                self.advance();
                let value = tok.value.clone();
                Ok(Expr::StringLit { tok, value })
            }
            TokenKind::InterpString => {
                self.advance();
                // 解码长度前缀编码的段：偶数=文本，奇数=表达式源码
                // （不再用 NUL 分隔——文本段可含 \0 转义字符）
                let segments = crate::lexer::decode_interp_parts(&tok.value)
                    .ok_or_else(|| ParseError {
                        msg: "插值字符串内部编码损坏 (可能原因：源码含非法字符)".into(),
                        line: tok.line,
                    })?;
                let mut parts: Vec<InterpPart> = Vec::new();
                for (i, seg) in segments.iter().enumerate() {
                    if i % 2 == 0 {
                        // 文本段（跳过空文本以简化，但保留首尾空串以确保拼接正确）
                        parts.push(InterpPart::Text(seg.to_string()));
                    } else {
                        // 表达式段：用子 parser 解析
                        let sub_tokens = crate::lexer::tokenize(seg, "<interp>")
                            .map_err(|e| ParseError { msg: format!("插值表达式词法错误: {}", e), line: tok.line })?;
                        let mut sub_parser = Parser::new(sub_tokens, "<interp>");
                        let expr = sub_parser.parse_expr()?;
                        parts.push(InterpPart::Expr(expr));
                    }
                }
                Ok(Expr::InterpStringLit { tok, parts })
            }
            TokenKind::True => { self.advance(); Ok(Expr::BoolLit { tok, value: true }) }
            TokenKind::False => { self.advance(); Ok(Expr::BoolLit { tok, value: false }) }
            TokenKind::Undefined => { self.advance(); Ok(Expr::UndefinedLit { tok }) }
            TokenKind::Ident => {
                // map{...} 有序映射字面量：map 后紧跟 { 时识别
                if tok.value == "map" && self.peek_at(1).kind == TokenKind::LBrace {
                    self.advance();  // 消费 map
                    self.advance();  // 消费 {
                    let mut pairs = Vec::new();
                    while !self.check(TokenKind::RBrace) {
                        let key = match self.peek().kind {
                            TokenKind::Ident => self.advance().value,
                            TokenKind::String => self.advance().value,
                            _ => return Err(self.err("map 键必须是标识符或字符串")),
                        };
                        self.expect(TokenKind::Colon, "':'")?;
                        let val = self.parse_expr()?;
                        pairs.push((key, val));
                        if !self.match_token(TokenKind::Comma) { break; }
                    }
                    self.expect(TokenKind::RBrace, "'}'")?;
                    return Ok(Expr::OrdMapLit { tok, pairs });
                }
                self.advance();
                let name = tok.value.clone();
                // iota 替换：在 const 分组内，iota 标识符替换为当前计数器值的整数字面量
                if name == "iota" {
                    if let Some(v) = self.iota_counter {
                        return Ok(Expr::IntLit { tok, value: v });
                    }
                    // 不在 const 分组内：当作普通标识符（运行时会是 undefined）
                }
                Ok(Expr::Ident { tok, name })
            }
            TokenKind::LParen => {
                self.advance();
                let expr = self.parse_expr()?;
                self.expect(TokenKind::RParen, "')'")?;
                Ok(expr)
            }
            TokenKind::LBracket => {
                self.advance();
                let mut elems = Vec::new();
                while !self.check(TokenKind::RBracket) {
                    elems.push(self.parse_expr()?);
                    if !self.match_token(TokenKind::Comma) { break; }
                }
                self.expect(TokenKind::RBracket, "']'")?;
                Ok(Expr::ArrayLit { tok, elems })
            }
            TokenKind::LBrace => {
                self.advance();
                let mut pairs = Vec::new();
                while !self.check(TokenKind::RBrace) {
                    let key = match self.peek().kind {
                        TokenKind::Ident => self.advance().value,
                        TokenKind::String => self.advance().value,
                        _ => return Err(self.err("对象键必须是标识符或字符串")),
                    };
                    self.expect(TokenKind::Colon, "':'")?;
                    let val = self.parse_expr()?;
                    pairs.push((key, val));
                    if !self.match_token(TokenKind::Comma) { break; }
                }
                self.expect(TokenKind::RBrace, "'}'")?;
                Ok(Expr::MapLit { tok, pairs })
            }
            TokenKind::Func => {
                self.advance();
                let func = self.parse_func_lit_body(tok, None)?;
                Ok(Expr::FuncLit { tok: func.tok.clone(), func })
            }
            _ => Err(self.err(format!("意外的 Token: {:?} (可能原因：表达式语法错误)", tok.kind))),
        }
    }
}

/// expr_to_target 将表达式转为赋值目标。
///
/// 非法目标（字面量、函数调用、二元表达式等）返回 None，
/// 由调用方报"无效的赋值目标"（此前兜底为空名变量会被静默编译，掩盖错误）。
fn expr_to_target(expr: Expr) -> Option<AssignTarget> {
    match expr {
        Expr::Ident { name, .. } => Some(AssignTarget::Name(name)),
        Expr::IndexExpr { obj, index, .. } => Some(AssignTarget::Index { obj, index }),
        Expr::MemberExpr { obj, name, .. } => Some(AssignTarget::Member { obj, name }),
        Expr::Deref { expr, .. } => Some(AssignTarget::Deref { expr }),
        _ => None,
    }
}

/// compound_assign_op 将复合赋值 token 映射为对应的二元运算符。
/// 非复合赋值 token 返回 None。
fn compound_assign_op(kind: TokenKind) -> Option<BinaryOp> {
    match kind {
        TokenKind::PlusAssign => Some(BinaryOp::Add),
        TokenKind::MinusAssign => Some(BinaryOp::Sub),
        TokenKind::StarAssign => Some(BinaryOp::Mul),
        TokenKind::SlashAssign => Some(BinaryOp::Div),
        TokenKind::PercentAssign => Some(BinaryOp::Mod),
        TokenKind::NullCoalAssign => Some(BinaryOp::NullCoal),
        TokenKind::AmpAssign => Some(BinaryOp::BitAnd),
        TokenKind::PipeAssign => Some(BinaryOp::BitOr),
        TokenKind::CaretAssign => Some(BinaryOp::BitXor),
        TokenKind::ShlAssign => Some(BinaryOp::BitShl),
        TokenKind::ShrAssign => Some(BinaryOp::BitShr),
        _ => None,
    }
}

/// parse_program 便捷函数。
pub fn parse_program(tokens: Vec<Token>, file: &str) -> Result<Program, ParseError> {
    let mut p = Parser::new(tokens, file);
    p.parse()
}

/// parse_int_literal 解析整数字面量，支持十进制、0x 十六进制、0o 八进制、0b 二进制。
///
/// lexer 产出的 Int token value 保留原始前缀（如 "0xFF"、"0b1010"），
/// 故此处按前缀分发到 from_str_radix。十进制直接用 i64::from_str。
/// 下划线分隔符（如 1_000）也被剔除以便书写大数。
fn parse_int_literal(s: &str) -> Result<i64, std::num::ParseIntError> {
    // 剔除下划线分隔符（数字字面量中的 _ 无意义，如 1_000_000）
    let cleaned: String = s.chars().filter(|c| *c != '_').collect();
    if let Some(rest) = cleaned.strip_prefix("0x").or_else(|| cleaned.strip_prefix("0X")) {
        return i64::from_str_radix(rest, 16);
    }
    if let Some(rest) = cleaned.strip_prefix("0o").or_else(|| cleaned.strip_prefix("0O")) {
        return i64::from_str_radix(rest, 8);
    }
    if let Some(rest) = cleaned.strip_prefix("0b").or_else(|| cleaned.strip_prefix("0B")) {
        return i64::from_str_radix(rest, 2);
    }
    cleaned.parse::<i64>()
}
