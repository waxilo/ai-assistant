fn main() {
    // Windows 测试可执行文件没有应用清单，而 tauri 的对话框代码静态引用了
    // comctl32 v6 的 TaskDialogIndirect。改为延迟加载：测试进程不调用
    // 对话框时就不会在启动阶段解析该符号（否则报 0xc0000139）。
    // 仅 Windows 目标加这个链接参数（macOS 的 clang 会把它当输入文件报错）。
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        println!("cargo:rustc-link-arg=/DELAYLOAD:comctl32.dll");
        println!("cargo:rustc-link-lib=delayimp");
    }
    tauri_build::build()
}
