//! 补丁应用器 · Patcher
//!
//! GUI: 把源文件拖进「源文件」框，把 unified diff 拖进「补丁」框，
//! 点「应用补丁」得到新文件。
//!
//! CLI: `patcher --apply <源文件> <补丁文件>` 把结果打到标准输出。

// Release 版以 GUI 子系统启动，双击运行时不再弹出黑色命令行窗口；
// debug 版保留控制台，方便看崩溃信息与 CLI 输出。
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod clipboard;
mod history;
mod patch;

fn main() -> eframe::Result<()> {
    let args: Vec<String> = std::env::args().collect();

    if args.len() >= 4 && (args[1] == "--apply" || args[1] == "-a") {
        // `patcher --apply <src> <patch> [--section N]`
        let mut files: Vec<String> = Vec::new();
        let mut section: Option<usize> = None;
        let mut i = 2usize;
        while i < args.len() {
            if args[i] == "--section" && i + 1 < args.len() {
                section = args[i + 1].parse().ok();
                i += 2;
            } else {
                files.push(args[i].clone());
                i += 1;
            }
        }
        if files.len() != 2 {
            eprintln!("参数错误：请给出 <源文件> <补丁文件> 两个路径。");
            std::process::exit(2);
        }
        let src_path = std::path::PathBuf::from(&files[0]);
        let patch_path = std::path::PathBuf::from(&files[1]);
        let src = match std::fs::read_to_string(&src_path) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("读取源文件失败：{e}");
                std::process::exit(1);
            }
        };
        let diff = match std::fs::read_to_string(&patch_path) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("读取补丁失败：{e}");
                std::process::exit(1);
            }
        };
        // The whole source path is passed on: it is what tells two patch
        // sections with the same file name apart.
        let src_path_str = src_path.to_string_lossy().to_string();
        match patch::apply_patch(&src, &diff, Some(src_path_str.as_str()), section) {
            Ok((out, report)) => {
                eprintln!("{report}");
                print!("{out}");
                Ok(())
            }
            Err(e) => {
                eprintln!("应用失败：{e}");
                std::process::exit(1);
            }
        }
    } else if args.len() >= 2 && (args[1] == "--help" || args[1] == "-h") {
        println!("用法:\n  patcher                        启动图形界面\n  patcher --apply <src> <patch> [--section N]\n                                命令行应用补丁（结果输出到 stdout）\n                                --section N 指定多文件补丁里要应用的文件段落序号（从 0 开始）");
        Ok(())
    } else {
        let options = eframe::NativeOptions {
            viewport: eframe::egui::ViewportBuilder::default()
                .with_inner_size([1180.0, 860.0])
                .with_min_inner_size([860.0, 640.0])
                .with_title("补丁应用器 · Patcher"),
            ..Default::default()
        };
        eframe::run_native(
            "补丁应用器 · Patcher",
            options,
            Box::new(|cc| Ok(Box::new(app::PatcherApp::new(cc)))),
        )
    }
}
