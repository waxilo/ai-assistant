fn main() {
    // 测试可执行文件没有应用清单，而 tauri 的对话框代码静态引用了
    // comctl32 v6 的 TaskDialogIndirect。改为延迟加载：测试进程不调用
    // 对话框时就不会在启动阶段解析该符号（否则报 0xc0000139）。
    println!("cargo:rustc-link-arg=/DELAYLOAD:comctl32.dll");
    println!("cargo:rustc-link-lib=delayimp");
    tauri_build::build()
}
