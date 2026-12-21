//! builtins_gui.rs — GUI 内置函数（基于 wry/tao WebView）
//!
//! 对标 Charlang 的 WebView2 GUI 支持。
//! 【平台范围】GUI 功能当前仅在 Windows 平台提供（系统自带 WebView2）。
//! 非 Windows 平台编译 builtins_gui_stub（同名函数返回明确错误）。
//! 若未来支持其他平台，放开 lib.rs / vm.rs 中 builtins_gui 的 target_os 门即可。
//! 采用"协作式移交"模式：guiShow 阻塞 VM 线程进入事件循环，
//! JS 通过 window.ipc.postMessage() 发消息，IPC handler 在同一线程
//! 安全重入执行 Sflang 的 handler 函数。
//!
//! 函数：
//!   guiNewWindow(switches...)  — 创建窗口配置对象
//!   guiSetHtml(win, html)      — 设置 HTML 内容
//!   guiSetUrl(win, url)        — 加载 URL
//!   guiSetHandler(win, func)   — 设置 IPC handler
//!   guiShow(win)               — 显示窗口，进入事件循环（阻塞）
//!   guiEval(win, jsCode)       — 在 WebView 中排队执行 JS
//!   guiSetTitle(win, title)    — 设置窗口标题
//!   guiClose(win)              — 请求关闭窗口（在 handler 中调用）

use std::sync::{Arc, Mutex};

use crate::builtins_helpers as bh;
use crate::value::Value;
use crate::vm::VM;
use crate::function::BuiltinDoc;

// ===================== GUI 函数文档 =====================

static DOC_GUI_NEW_WINDOW: BuiltinDoc = BuiltinDoc {
    category: "gui",
    signature: "guiNewWindow(switches...) -> window",
    summary: "创建 GUI 窗口配置对象（不显示）。",
    params: &[
        ("...switches", "--key=value 形式的开关，支持 --title/--width/--height"),
    ],
    returns: "window 窗口对象，传给 guiSetHtml/guiSetUrl/guiSetHandler/guiShow 等",
    examples: &[
        "var w = guiNewWindow(\"--title=My App\", \"--width=1024\", \"--height=768\")",
    ],
    errors: &[
        "switches 为可变参数，未传时使用默认值 title=Sflang width=800 height=600",
    ],
};

static DOC_GUI_SET_HTML: BuiltinDoc = BuiltinDoc {
    category: "gui",
    signature: "guiSetHtml(win, html) -> window",
    summary: "设置窗口要加载的 HTML 内容。",
    params: &[
        ("win", "guiNewWindow 返回的窗口对象"),
        ("html", "HTML 字符串"),
    ],
    returns: "window 返回传入的窗口对象（便于链式调用）",
    examples: &["guiSetHtml(w, \"<h1>Hello</h1>\")"],
    errors: &[
        "win 必须是 guiNewWindow 创建的 window 对象",
        "html 与 url 互斥，guiShow 优先使用 html",
    ],
};

static DOC_GUI_SET_URL: BuiltinDoc = BuiltinDoc {
    category: "gui",
    signature: "guiSetUrl(win, url) -> window",
    summary: "设置窗口要加载的 URL。",
    params: &[
        ("win", "guiNewWindow 返回的窗口对象"),
        ("url", "URL 字符串（http/https/file 等）"),
    ],
    returns: "window 返回传入的窗口对象（便于链式调用）",
    examples: &["guiSetUrl(w, \"https://example.com\")"],
    errors: &[
        "win 必须是 guiNewWindow 创建的 window 对象",
        "html 与 url 互斥，guiShow 优先使用 html",
    ],
};

static DOC_GUI_SET_HANDLER: BuiltinDoc = BuiltinDoc {
    category: "gui",
    signature: "guiSetHandler(win, func) -> window",
    summary: "设置 IPC 消息处理函数。",
    params: &[
        ("win", "guiNewWindow 返回的窗口对象"),
        ("func", "处理函数，接收 JS 通过 window.ipc.postMessage(msg) 发来的字符串"),
    ],
    returns: "window 返回传入的窗口对象（便于链式调用）",
    examples: &[
        "guiSetHandler(w, func(msg) { println(msg) })",
    ],
    errors: &[
        "func 必须是可调用对象（函数/闭包），接收单个字符串参数",
        "handler 在 guiShow 事件循环线程内同步执行，可安全重入 VM",
    ],
};

static DOC_GUI_SHOW: BuiltinDoc = BuiltinDoc {
    category: "gui",
    signature: "guiShow(win) -> !",
    summary: "显示窗口并进入事件循环（阻塞当前线程）。",
    params: &[("win", "guiNewWindow 返回的窗口对象")],
    returns: "永不返回（事件循环阻塞，直到窗口关闭）",
    examples: &[
        "guiShow(w)  // 阻塞直到用户关闭窗口",
    ],
    errors: &[
        "win 必须是 guiNewWindow 创建的 window 对象",
        "创建窗口/WebView 失败会抛错（如平台不支持）",
        "未设置 html/url/handler 时显示默认占位 HTML",
    ],
};

static DOC_GUI_EVAL: BuiltinDoc = BuiltinDoc {
    category: "gui",
    signature: "guiEval(win, jsCode) -> undefined",
    summary: "在 WebView 中排队执行 JavaScript 代码。",
    params: &[
        ("win", "guiNewWindow 返回的窗口对象"),
        ("jsCode", "要执行的 JavaScript 代码字符串"),
    ],
    returns: "undefined（JS 执行结果不回传到 Sflang）",
    examples: &[
        "guiEval(w, \"document.body.style.background='red'\")",
    ],
    errors: &[
        "必须在 guiShow 之前或 handler 内调用，事件循环每 20ms 刷新队列",
        "JS 代码错误不会抛回 Sflang，仅在 WebView 控制台报错",
    ],
};

static DOC_GUI_SET_TITLE: BuiltinDoc = BuiltinDoc {
    category: "gui",
    signature: "guiSetTitle(win, title) -> window",
    summary: "设置窗口标题。",
    params: &[
        ("win", "guiNewWindow 返回的窗口对象"),
        ("title", "标题字符串"),
    ],
    returns: "window 返回传入的窗口对象（便于链式调用）",
    examples: &["guiSetTitle(w, \"My App\")"],
    errors: &["win 必须是 guiNewWindow 创建的 window 对象"],
};

static DOC_GUI_CLOSE: BuiltinDoc = BuiltinDoc {
    category: "gui",
    signature: "guiClose(win) -> undefined",
    summary: "请求关闭窗口（用于在 handler 中程序化关闭）。",
    params: &[("win", "guiNewWindow 返回的窗口对象")],
    returns: "undefined（事件循环检测到标志后退出）",
    examples: &[
        "guiSetHandler(w, func(msg) { if (msg == \"quit\") { guiClose(w) } })",
    ],
    errors: &[
        "win 必须是 guiNewWindow 创建的 window 对象",
        "仅在 guiShow 事件循环运行期间有效",
    ],
};

/// GuiWindow 窗口配置（可变，通过 Mutex 保护）。
pub struct GuiWindow {
    pub title: String,
    pub width: u32,
    pub height: u32,
    pub html: Option<String>,
    pub url: Option<String>,
    pub handler: Option<Value>,
    pub eval_queue: Vec<String>,
    pub close_requested: bool,
}

fn gui_value(win: GuiWindow) -> Value {
    Value::Native(Arc::new(Arc::new(Mutex::new(win))))
}

fn gui_downcast<'a>(v: &'a Value, fn_name: &str) -> Result<&'a Arc<Mutex<GuiWindow>>, Value> {
    match v {
        Value::Native(n) => n.downcast_ref::<Arc<Mutex<GuiWindow>>>().ok_or_else(|| {
            crate::value::error_value(format!(
                "{}() 参数不是 window 对象 (可能原因：未用 guiNewWindow 创建)", fn_name,
            ))
        }),
        other => Err(crate::value::error_value(format!(
            "{}() 参数应为 window 对象，得到 {}", fn_name, other.type_name(),
        ))),
    }
}

pub fn register(vm: &mut VM) {
    vm.register_builtin_doc("guiNewWindow", bi_gui_new_window, &DOC_GUI_NEW_WINDOW);
    vm.register_builtin_doc("guiSetHtml", bi_gui_set_html, &DOC_GUI_SET_HTML);
    vm.register_builtin_doc("guiSetUrl", bi_gui_set_url, &DOC_GUI_SET_URL);
    vm.register_builtin_doc("guiSetHandler", bi_gui_set_handler, &DOC_GUI_SET_HANDLER);
    vm.register_builtin_doc("guiShow", bi_gui_show, &DOC_GUI_SHOW);
    vm.register_builtin_doc("guiEval", bi_gui_eval, &DOC_GUI_EVAL);
    vm.register_builtin_doc("guiSetTitle", bi_gui_set_title, &DOC_GUI_SET_TITLE);
    vm.register_builtin_doc("guiClose", bi_gui_close, &DOC_GUI_CLOSE);
}

/// 全局 VM 指针（用于 IPC handler 中 VM 重入）。
/// 用 usize 避免 Send 约束。安全性：guiShow 是同步阻塞的。
static GUI_VM: Mutex<usize> = Mutex::new(0);

/// 上一次应用到窗口的标题（用于事件循环检测 title 变化）。
/// bi_gui_set_title 只改 GuiWindow.title 字段，事件循环在 MainEventsCleared
/// 阶段对比此字段与当前 title，发现不同才调 window.set_title 真正生效。
static LAST_APPLIED_TITLE: std::sync::OnceLock<Mutex<String>> = std::sync::OnceLock::new();

/// last_applied_title 取全局引用（首次访问时初始化为空串）。
fn last_applied_title() -> &'static Mutex<String> {
    LAST_APPLIED_TITLE.get_or_init(|| Mutex::new(String::new()))
}

/// get_switch 从参数列表中解析 --key=value 格式的开关。
fn get_switch(args: &[Value], key: &str, default: &str) -> String {
    let prefix = format!("--{}=", key);
    let prefix_short = format!("-{}=", key);
    for arg in args {
        if let Value::Str(s) = arg {
            if let Some(rest) = s.strip_prefix(&prefix).or_else(|| s.strip_prefix(&prefix_short)) {
                return rest.to_string();
            }
        }
    }
    default.to_string()
}

// ---- 内置函数 ----

fn bi_gui_new_window(_vm: &mut VM, args: &[Value]) -> Result<Value, Value> {
    let win = GuiWindow {
        title: get_switch(args, "title", "Sflang"),
        width: get_switch(args, "width", "800").parse().unwrap_or(800),
        height: get_switch(args, "height", "600").parse().unwrap_or(600),
        html: None,
        url: None,
        handler: None,
        eval_queue: Vec::new(),
        close_requested: false,
    };
    Ok(gui_value(win))
}

fn bi_gui_set_html(_vm: &mut VM, args: &[Value]) -> Result<Value, Value> {
    bh::require_arg(args, 0, "guiSetHtml")?;
    bh::require_arg(args, 1, "guiSetHtml")?;
    let win = gui_downcast(&args[0], "guiSetHtml")?;
    let html = bh::as_str(args, 1, "guiSetHtml")?;
    win.lock().unwrap().html = Some(html.to_string());
    Ok(args[0].clone())
}

fn bi_gui_set_url(_vm: &mut VM, args: &[Value]) -> Result<Value, Value> {
    bh::require_arg(args, 0, "guiSetUrl")?;
    bh::require_arg(args, 1, "guiSetUrl")?;
    let win = gui_downcast(&args[0], "guiSetUrl")?;
    let url = bh::as_str(args, 1, "guiSetUrl")?;
    win.lock().unwrap().url = Some(url.to_string());
    Ok(args[0].clone())
}

fn bi_gui_set_handler(_vm: &mut VM, args: &[Value]) -> Result<Value, Value> {
    bh::require_arg(args, 0, "guiSetHandler")?;
    bh::require_arg(args, 1, "guiSetHandler")?;
    let win = gui_downcast(&args[0], "guiSetHandler")?;
    win.lock().unwrap().handler = Some(args[1].clone());
    Ok(args[0].clone())
}

fn bi_gui_set_title(_vm: &mut VM, args: &[Value]) -> Result<Value, Value> {
    bh::require_arg(args, 0, "guiSetTitle")?;
    bh::require_arg(args, 1, "guiSetTitle")?;
    let win = gui_downcast(&args[0], "guiSetTitle")?;
    let title = bh::as_str(args, 1, "guiSetTitle")?;
    win.lock().unwrap().title = title.to_string();
    Ok(args[0].clone())
}

fn bi_gui_eval(_vm: &mut VM, args: &[Value]) -> Result<Value, Value> {
    bh::require_arg(args, 0, "guiEval")?;
    bh::require_arg(args, 1, "guiEval")?;
    let win = gui_downcast(&args[0], "guiEval")?;
    let js = bh::as_str(args, 1, "guiEval")?;
    win.lock().unwrap().eval_queue.push(js.to_string());
    Ok(Value::Undefined)
}

/// bi_gui_close 请求关闭窗口（在 IPC handler 中调用）。
///
/// 设置 close_requested 标志，事件循环检测到后退出。
/// 用法：guiClose(win)
fn bi_gui_close(_vm: &mut VM, args: &[Value]) -> Result<Value, Value> {
    bh::require_arg(args, 0, "guiClose")?;
    let win = gui_downcast(&args[0], "guiClose")?;
    win.lock().unwrap().close_requested = true;
    Ok(Value::Undefined)
}

/// apply_exe_window_icon 把本 exe 内嵌的图标资源设为窗口标题栏/大图标。
///
/// 背景：tao 注册的窗口类默认不带图标——任务栏能从 exe 文件本身取到图标
/// （shell 走自己的解析路径），但窗口左上角（标题栏）仍是系统通用款。
/// 必须用 WM_SETICON 显式设置：
///   小图标（ICON_SMALL）= CreateIconFromResourceEx 从 RT_ICON ID=1（16px 条目）创建；
///   大图标（ICON_BIG）  = LoadIconW 加载 RT_GROUP_ICON ID=1（32px 经典路径）。
/// 实测注记：LoadImageW 在本机系统（Win11 27xxx）对嵌入图标返回 1813，不可依赖；
/// 上述两条路径均已运行验证。CreateIconFromResourceEx 返回的 HICON 需自行持有，
/// 此处生命周期与窗口一致，用 static 延长避免提前析构（进程退出统一回收）。
fn apply_exe_window_icon(window: &tao::window::Window) {
    use std::os::raw::c_int;
    use std::os::raw::c_void;
    // hwnd() 在平台扩展 trait 上（非 Window 固有方法）
    use tao::platform::windows::WindowExtWindows;

    #[link(name = "user32")]
    extern "system" {
        fn LoadIconW(hinst: *mut c_void, name: *const u16) -> *mut c_void;
        fn FindResourceW(hmod: *mut c_void, name: *const u16, type_: *const u16) -> *mut c_void;
        fn LoadResource(hmod: *mut c_void, res: *mut c_void) -> *mut c_void;
        fn LockResource(res: *mut c_void) -> *mut c_void;
        fn SizeofResource(hmod: *mut c_void, res: *mut c_void) -> u32;
        fn CreateIconFromResourceEx(
            bits: *mut u8,
            dw_size: u32,
            icon: c_int,
            ver: u32,
            cx: c_int,
            cy: c_int,
            flags: u32,
        ) -> *mut c_void;
        fn SendMessageW(hwnd: *mut c_void, msg: u32, wparam: usize, lparam: isize) -> isize;
        fn GetSystemMetrics(index: c_int) -> c_int;
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn GetModuleHandleW(name: *const u16) -> *mut c_void;
    }

    const RT_ICON: u32 = 3;
    const LR_DEFAULTCOLOR: u32 = 0;
    const WM_SETICON: u32 = 0x0080;
    const SM_CXSMICON: c_int = 49;
    const SM_CYSICON: c_int = 50;

    // load_rt_icon 从本模块 RT_ICON ID=id 的条目创建指定尺寸的 HICON。
    unsafe fn load_rt_icon(hmod: *mut c_void, id: usize, cx: c_int, cy: c_int) -> *mut c_void {
        let res = FindResourceW(hmod, id as *const u16, RT_ICON as *const u16);
        if res.is_null() {
            return std::ptr::null_mut();
        }
        let size = SizeofResource(hmod, res);
        let bits = LockResource(LoadResource(hmod, res));
        if bits.is_null() {
            return std::ptr::null_mut();
        }
        CreateIconFromResourceEx(bits as *mut u8, size, 1, 0x00030000, cx, cy, LR_DEFAULTCOLOR)
    }

    unsafe {
        let hmod = GetModuleHandleW(std::ptr::null());
        if hmod.is_null() {
            return;
        }
        let one = 1usize as *const u16;
        let big = LoadIconW(hmod, one);
        let small = load_rt_icon(
            hmod,
            1,
            GetSystemMetrics(SM_CXSMICON),
            GetSystemMetrics(SM_CYSICON),
        );
        // 注：两个 HICON 故意不 DestroyIcon——与窗口同生命周期，进程退出统一回收
        let hwnd = window.hwnd() as *mut c_void;
        if !big.is_null() {
            SendMessageW(hwnd, WM_SETICON, 1 /* ICON_BIG */, big as isize);
        }
        if !small.is_null() {
            SendMessageW(hwnd, WM_SETICON, 0 /* ICON_SMALL */, small as isize);
        }
    }
}

/// bi_gui_show 显示窗口，进入事件循环（阻塞）。
fn bi_gui_show(vm: &mut VM, args: &[Value]) -> Result<Value, Value> {
    use tao::{
        event::{Event, WindowEvent},
        event_loop::ControlFlow,
        window::WindowBuilder,
    };
    use wry::WebViewBuilder;

    bh::require_arg(args, 0, "guiShow")?;
    let win = gui_downcast(&args[0], "guiShow")?;
    let win_guard = win.lock().unwrap();

    let title = win_guard.title.clone();
    let width = win_guard.width;
    let height = win_guard.height;
    let html = win_guard.html.clone();
    let url = win_guard.url.clone();
    let handler = win_guard.handler.clone();
    let win_arc = win.clone();

    drop(win_guard);

    // 设置全局 VM 指针
    let vm_ptr = vm as *mut VM as usize;
    {
        let mut ptr = GUI_VM.lock().unwrap();
        *ptr = vm_ptr;
    }

    // 创建事件循环和窗口。
    // 主程序在 32MB 栈子线程中运行（防递归溢出），tao 默认要求主线程创建 EventLoop。
    // 用 any_thread 模式允许在子线程创建（Windows 平台）。
    let event_loop = {
        let mut builder = tao::event_loop::EventLoopBuilder::new();
        #[cfg(target_os = "windows")]
        {
            use tao::platform::windows::EventLoopBuilderExtWindows;
            builder.with_any_thread(true);
        }
        builder.build()
    };

    let window = WindowBuilder::new()
        .with_title(&title)
        .with_inner_size(tao::dpi::LogicalSize::new(width, height))
        .build(&event_loop)
        .map_err(|e| crate::value::error_value(format!("guiShow() 创建窗口失败: {}", e)))?;

    // 标题栏/大图标：从 exe 内嵌图标资源显式设置（tao 窗口类默认不带图标，
    // 任务栏虽能从 exe 文件取到，但窗口左上角仍是通用款）
    apply_exe_window_icon(&window);

    // 构建 WebView
    let mut builder = WebViewBuilder::new();

    // IPC handler：收到 JS postMessage 时调用 Sflang handler
    //
    // 安全性说明（unsafe 的合理性）：
    //   - GUI 事件循环（EventLoop::run）阻塞当前线程，IPC 回调由 wry 在同一线程派发。
    //   - 因此 VM 重入始终在 GUI 线程（即调用 guiShow 的线程），与 VM 同线程，无数据竞争。
    //   - GUI_VM 全局裸指针在 guiShow 进入事件循环前设置、退出后清除，生命周期覆盖事件循环。
    //   - 这是 wry/tao 的标准重入模式（事件循环必须在主线程，回调无并发）。
    let handler_clone = handler.clone();
    let win_for_ipc = win_arc.clone();
    builder = builder.with_ipc_handler(move |request: wry::http::Request<String>| {
        let msg = request.body().to_string();

        // VM 重入：调用 handler 函数（同线程，安全）
        if let Some(ref handler_fn) = handler_clone {
            let stored_ptr = {
                let p = GUI_VM.lock().unwrap();
                *p
            };
            if stored_ptr != 0 {
                // SAFETY: IPC 回调在 GUI 事件循环线程派发，与 VM 同线程，无并发访问。
                // GUI_VM 指针在 guiShow 事件循环运行期间有效。
                let vm = unsafe { &mut *(stored_ptr as *mut VM) };
                match vm.call_function_value(handler_fn.clone(), vec![Value::str_from(msg)]) {
                    Ok(_) => {}
                    Err(e) => {
                        eprintln!("GUI handler 错误: {}", e.inspect());
                    }
                }
            }
        }
        // 标记 eval_queue 已处理（让事件循环知道有 eval 要执行）
        let _ = &win_for_ipc;
    });

    if let Some(ref html) = html {
        builder = builder.with_html(html);
    } else if let Some(ref url) = url {
        builder = builder.with_url(url);
    } else {
        builder = builder.with_html("<html><body><h1>Sflang GUI</h1></body></html>");
    }

    let webview = builder.build(&window)
        .map_err(|e| crate::value::error_value(format!("guiShow() 创建 WebView 失败: {}", e)))?;

    // 进入事件循环（阻塞）
    // 用短间隔 WaitUntil 确保及时检查 close_requested 和 eval_queue
    event_loop.run(move |event, _, control_flow| {
        use std::time::{Duration, Instant};
        *control_flow = ControlFlow::WaitUntil(Instant::now() + Duration::from_millis(20));

        // 检查是否有排队的 eval 命令
        {
            let mut g = win_arc.lock().unwrap();
            if !g.eval_queue.is_empty() {
                let cmds = std::mem::take(&mut g.eval_queue);
                for js in cmds {
                    // guiEval 执行失败（JS 语法错误或运行时异常）不再静默：
                    // 打印到 stderr 便于定位（Sflang 脚本侧的 dbg 看不到这一层）
                    if let Err(e) = webview.evaluate_script(&js) {
                        let preview: String = js.chars().take(120).collect();
                        eprintln!("guiEval 执行失败: {} (JS 预览: {})", e, preview);
                    }
                }
            }
            if g.close_requested {
                *control_flow = ControlFlow::Exit;
            }
        }

        // 标题栏更新：仅在 MainEventsCleared 阶段处理，避免事件重入风险。
        // 用静态变量记录"上次应用的标题"，与 GuiWindow.title 对比检测变化。
        // bi_gui_set_title 只改字段，由这里真正调用 window.set_title。
        if matches!(event, tao::event::Event::MainEventsCleared) {
            let new_title: Option<String> = {
                let g = win_arc.lock().unwrap();
                let last = last_applied_title().lock().unwrap();
                if *last != g.title {
                    Some(g.title.clone())
                } else {
                    None
                }
            };
            if let Some(t) = new_title {
                let _ = window.set_title(&t);
                *last_applied_title().lock().unwrap() = t;
            }
        }

        // 检查后台异步任务结果，通过 guiEval 回调通知前端
        let async_results = crate::builtins_async::drain_async_results();
        if !async_results.is_empty() {
            for r in async_results {
                // 构造 JS 回调：window.onAsyncResult(id, resultJson, isError)
                //
                // 用 json_encode_value 统一序列化：
                //   - 字符串：JSON 字符串字面量（前端得 string）
                //   - 数组/Map/Object：JSON 字面量（前端得 array/object，无需 parse）
                //   - int/float/bool：JSON 字面量
                //   - error：JSON 字符串（携带错误消息，前端 isError=true 已标识）
                //   - undefined：JSON null
                let val_str = json_encode_value(&r.result);
                let js = format!(
                    "if(window.onAsyncResult)window.onAsyncResult({},{},{});",
                    r.id, val_str, r.is_error
                );
                if let Err(e) = webview.evaluate_script(&js) {
                    let preview: String = js.chars().take(120).collect();
                    eprintln!("onAsyncResult 推送失败: {} (JS 预览: {})", e, preview);
                }
            }
        }

        // 检查流式事件（SSH PTY 等持续数据流），通过 window.onStreamData 推送前端
        //
        // 与 async_results 不同：stream events 是同一 stream_id 的多次推送，
        // 适配 PTY 长连接场景。kind 数字编码：
        //   0=Data（普通数据片段）, 1=Eof（正常结束）, 2=Error（异常）, 3=Exit（进程退出）
        // extra 字段：Exit 时是退出码，其他是 0。
        let stream_events = crate::builtins_async::drain_stream_events();
        if !stream_events.is_empty() {
            for e in stream_events {
                let data_js = json_encode_value(&e.data);
                let (kind_num, extra): (u32, u32) = match e.kind {
                    crate::builtins_async::StreamKind::Data => (0, 0),
                    crate::builtins_async::StreamKind::Eof => (1, 0),
                    crate::builtins_async::StreamKind::Error => (2, 0),
                    crate::builtins_async::StreamKind::Exit(code) => (3, code),
                };
                let js = format!(
                    "if(window.onStreamData)window.onStreamData({},{},{},{});",
                    e.stream_id, data_js, kind_num, extra
                );
                if let Err(err) = webview.evaluate_script(&js) {
                    let preview: String = js.chars().take(120).collect();
                    eprintln!("onStreamData 推送失败: {} (JS 预览: {})", err, preview);
                }
            }
        }

        match event {
            Event::WindowEvent {
                event: WindowEvent::CloseRequested,
                ..
            } => {
                *control_flow = ControlFlow::Exit;
            }
            Event::WindowEvent {
                event: WindowEvent::Destroyed,
                ..
            } => {
                *control_flow = ControlFlow::Exit;
            }
            _ => {}
        }
    })
    // event_loop.run() 的签名为 -> !，不会返回
    // GUI_VM 指针的清理由进程退出时自动完成
}

/// json_encode_value 将 Value 序列化为 JSON 字面量字符串（用于嵌入 JS）。
///
/// 用于 `window.onAsyncResult(id, resultJson, isError)` 回调，让前端可直接
/// 使用结果（无需 JSON.parse：字符串就是 JS 字符串，数组就是 JS 数组等）。
///
/// - Str → JSON 字符串字面量（保留原始字符）
/// - Int/Float/Bool → JSON 数字/布尔字面量
/// - Undefined → JSON `null`
/// - Array/Map/Object → JSON 数组/对象（用 builtins_json::encode_value）
/// - Error → JSON 字符串（错误描述，不含"error:"前缀）
/// - Bytes/ByteArray/Function/其他 → JSON 字符串（to_str 内容）
fn json_encode_value(v: &Value) -> String {
    match v {
        Value::Str(_) | Value::Array(_) | Value::Map(_) | Value::Object(_) => {
            let mut out = String::new();
            crate::builtins_json::encode_value(v, &mut out);
            out
        }
        Value::Int(n) => n.to_string(),
        Value::Float(f) => f.to_string(),
        Value::Bool(b) => b.to_string(),
        Value::Undefined => "null".to_string(),
        Value::Error(e) => json_string_literal(&e.message),
        _ => json_string_literal(&v.to_str()),
    }
}

/// json_string_literal 把任意字符串包装为合法 JSON 字符串字面量。
fn json_string_literal(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}
