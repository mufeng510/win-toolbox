//! 手动验证：对真实图片或目录运行压缩。
//!
//! 用法（从仓库根目录，经 scripts\cargo.ps1 注入 MSVC 环境）：
//!   powershell -ExecutionPolicy Bypass -File scripts\cargo.ps1 run -p tool-image-compress --example compress_dir -- <图片或目录...> [--mb 3] [--recursive] [--delete]
//!
//! 默认不递归、不删除原图，输出为同目录的「原名_压缩」。

use std::path::PathBuf;

use tool_image_compress::core::{build_options, collect_inputs, compress_all, human_size};

fn main() {
    let mut paths = Vec::new();
    let mut mb = 3.0f64;
    let mut recursive = false;
    let mut delete = false;

    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--mb" => {
                index += 1;
                mb = args
                    .get(index)
                    .and_then(|value| value.parse().ok())
                    .unwrap_or(mb);
            }
            "--recursive" => recursive = true,
            "--delete" => delete = true,
            other => paths.push(PathBuf::from(other)),
        }
        index += 1;
    }

    if paths.is_empty() {
        eprintln!(
            "用法：compress_dir <图片或目录...> [--mb 3] [--recursive] [--delete]"
        );
        std::process::exit(2);
    }

    let options = build_options(&serde_json::json!({
        "max_size_mb": mb,
        "recursive": recursive,
        "delete_source": delete,
    }));
    let collected = collect_inputs(&paths, options.recursive);
    for note in &collected.notes {
        println!("· {note}");
    }
    if collected.files.is_empty() {
        println!("没有找到可处理的图片。");
        return;
    }

    println!(
        "目标：{}，文件数：{}，递归：{}，删除原图：{}",
        human_size(options.max_size_bytes),
        collected.files.len(),
        options.recursive,
        options.delete_source
    );

    let outcomes = compress_all(collected.files, &options);
    for outcome in &outcomes {
        if let Some(error) = &outcome.error {
            println!("✗ {}：{error}", outcome.source.display());
        } else if let Some(reason) = &outcome.skipped {
            println!("· {}：{reason}", outcome.source.display());
        } else if let Some(output) = &outcome.output {
            let mode = match outcome.quality {
                Some(quality) => format!("JPEG q{quality}"),
                None => "PNG 无损".to_string(),
            };
            println!(
                "✓ {} → {}：{} → {}（{}，{}×{}{}）",
                outcome.source.display(),
                output.display(),
                human_size(outcome.original_bytes),
                human_size(outcome.output_bytes),
                mode,
                outcome.width,
                outcome.height,
                if outcome.resized { "，已缩小" } else { "" }
            );
        }
    }
}
