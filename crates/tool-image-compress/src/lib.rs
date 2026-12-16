//! 批量图片压缩工具 crate。
//!
//! 实现 `toolbox_core::Tool`，核心算法与文件安全流程在 `core` 模块中。
//! 目标：把图片（或目录里的图片）压到指定大小以内，同时保留 ICC 色彩配置与
//! EXIF 方向，避免颜色失真；输出为同目录的「原名_压缩」，绝不覆盖原文件。

pub mod core;

use std::path::{Path, PathBuf};

use toolbox_core::{
    Capabilities, MenuArg, MenuLocation, MenuVerb, RunContext, Tool, ToolReport, ToolboxError,
};

use crate::core::{build_options, collect_inputs, compress_all, human_size, CompressOptions, CompressOutcome};

#[derive(Debug, Default, Clone, Copy)]
pub struct ImageCompressTool;

impl ImageCompressTool {
    pub fn new() -> Self {
        Self
    }
}

impl Tool for ImageCompressTool {
    fn id(&self) -> &'static str {
        "image-compress"
    }

    fn name(&self) -> &'static str {
        "批量图片压缩"
    }

    fn description(&self) -> &'static str {
        "把图片或整个目录里的图片压到指定大小以内（如 3 MB）：优先降低 JPEG 质量，必要时等比缩小；保留 ICC 色彩配置与 EXIF 方向，避免颜色失真。输出为同目录的「原名_压缩」，绝不覆盖原文件。"
    }

    fn platforms(&self) -> &'static [&'static str] {
        &["windows", "macos", "linux"]
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            context_menu: vec![
                MenuVerb {
                    location: MenuLocation::Directory,
                    label: "压缩文件夹中的图片（限制大小）".to_string(),
                    arg: MenuArg::PathV,
                },
                MenuVerb {
                    location: MenuLocation::DirectoryBackground,
                    label: "压缩此处图片（限制大小）".to_string(),
                    arg: MenuArg::PathV,
                },
                MenuVerb {
                    location: MenuLocation::ImageFile,
                    label: "压缩此图片（限制大小）".to_string(),
                    arg: MenuArg::Path1,
                },
            ],
            system_tweak: false,
        }
    }

    fn run(&self, ctx: RunContext) -> toolbox_core::Result<ToolReport> {
        let options = build_options(&ctx.options);
        let paths = parse_paths(&ctx.options, ctx.target.as_deref())?;
        let collected = collect_inputs(&paths, options.recursive);

        if collected.files.is_empty() {
            let mut report = ToolReport::ok("没有找到可处理的图片。");
            report.details = collected.notes;
            return Ok(report);
        }

        let outcomes = compress_all(collected.files, &options);
        build_report(&outcomes, &collected.notes, &options)
    }
}

/// 从 `options.paths` 与 `ctx.target` 汇总输入路径；两者都没有时是参数错误。
fn parse_paths(
    options: &serde_json::Value,
    target: Option<&Path>,
) -> toolbox_core::Result<Vec<PathBuf>> {
    let mut paths = Vec::new();

    if let Some(array) = options.get("paths").and_then(|value| value.as_array()) {
        for (index, value) in array.iter().enumerate() {
            let text = value.as_str().ok_or_else(|| {
                ToolboxError::InvalidArgument(format!("paths[{index}] 不是字符串"))
            })?;
            if text.trim().is_empty() {
                return Err(ToolboxError::InvalidArgument(format!(
                    "paths[{index}] 是空字符串"
                )));
            }
            paths.push(PathBuf::from(text));
        }
    }

    if let Some(target) = target {
        paths.push(target.to_path_buf());
    }

    if paths.is_empty() {
        return Err(ToolboxError::InvalidArgument(
            "缺少目标路径：请选择图片文件或文件夹，或传入 paths 参数".to_string(),
        ));
    }
    Ok(paths)
}

fn build_report(
    outcomes: &[CompressOutcome],
    notes: &[String],
    options: &CompressOptions,
) -> toolbox_core::Result<ToolReport> {
    // 有输出就算压缩成功；删除原图失败只是警告，不应让用户以为压缩失败。
    let succeeded = outcomes
        .iter()
        .filter(|outcome| outcome.output.is_some())
        .count();
    let skipped = outcomes
        .iter()
        .filter(|outcome| outcome.skipped.is_some())
        .count();
    let failed = outcomes
        .iter()
        .filter(|outcome| outcome.output.is_none() && outcome.error.is_some())
        .count();

    let mut details = vec![format!(
        "目标大小：{}，递归子目录：{}，成功后删除原图：{}",
        human_size(options.max_size_bytes),
        if options.recursive { "是" } else { "否" },
        if options.delete_source { "是" } else { "否" }
    )];
    details.extend(notes.iter().cloned());

    let mut total_before = 0u64;
    let mut total_after = 0u64;
    for outcome in outcomes {
        if let Some(reason) = &outcome.skipped {
            details.push(format!("· {}：{reason}", outcome.source.display()));
        } else if let Some(output) = &outcome.output {
            total_before += outcome.original_bytes;
            total_after += outcome.output_bytes;
            let mode = match outcome.quality {
                Some(quality) => format!("JPEG 质量 {quality}"),
                None => "PNG 无损".to_string(),
            };
            let resized = if outcome.resized { "，已等比缩小" } else { "" };
            let deleted = if outcome.deleted_source {
                "，原图已删除"
            } else {
                ""
            };
            details.push(format!(
                "✓ {} → {}：{} → {}（{}，{}×{}{}）{}",
                outcome.source.display(),
                output.display(),
                human_size(outcome.original_bytes),
                human_size(outcome.output_bytes),
                mode,
                outcome.width,
                outcome.height,
                resized,
                deleted
            ));
        } else if let Some(error) = &outcome.error {
            details.push(format!("✗ {}：{error}", outcome.source.display()));
        }
        for warning in &outcome.warnings {
            details.push(format!("  ⚠ {}", warning));
        }
        // 压缩成功但删除原图失败：error 与 output 同时存在，作为警告展示。
        if outcome.output.is_some() {
            if let Some(error) = &outcome.error {
                details.push(format!("  ⚠ {error}"));
            }
        }
    }

    if total_before > 0 {
        details.push(format!(
            "合计：{} → {}（节省 {}）",
            human_size(total_before),
            human_size(total_after),
            human_size(total_before.saturating_sub(total_after))
        ));
    }

    let message = format!("成功 {succeeded} 张，跳过 {skipped} 张，失败 {failed} 张");
    let mut report = if failed == 0 {
        ToolReport::ok(message)
    } else {
        ToolReport::fail(message)
    };
    report.details = details;
    Ok(report)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    use image::{Rgb, RgbImage};

    use super::*;

    static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let path = std::env::temp_dir().join(format!(
                "imgcompress-lib-test-{}-{nanos}-{seq}",
                std::process::id()
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }

        fn join(&self, name: &str) -> PathBuf {
            self.0.join(name)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn metadata_matches_spec() {
        let tool = ImageCompressTool::new();
        assert_eq!(tool.id(), "image-compress");
        assert_eq!(tool.name(), "批量图片压缩");
        assert_eq!(tool.platforms(), &["windows", "macos", "linux"][..]);
        assert!(!tool.capabilities().system_tweak);
        assert_eq!(tool.capabilities().context_menu.len(), 3);
    }

    #[test]
    fn parse_paths_accepts_options_and_target() {
        let options = serde_json::json!({ "paths": ["C:/a.png", "C:/b"] });
        let paths = parse_paths(&options, Some(Path::new("C:/c"))).unwrap();
        assert_eq!(
            paths,
            vec![
                PathBuf::from("C:/a.png"),
                PathBuf::from("C:/b"),
                PathBuf::from("C:/c")
            ]
        );
    }

    #[test]
    fn parse_paths_rejects_empty_and_missing() {
        assert!(matches!(
            parse_paths(&serde_json::json!({}), None),
            Err(ToolboxError::InvalidArgument(_))
        ));
        assert!(matches!(
            parse_paths(&serde_json::json!({ "paths": [] }), None),
            Err(ToolboxError::InvalidArgument(_))
        ));
        assert!(matches!(
            parse_paths(&serde_json::json!({ "paths": [""] }), None),
            Err(ToolboxError::InvalidArgument(_))
        ));
        assert!(matches!(
            parse_paths(&serde_json::json!({ "paths": [1] }), None),
            Err(ToolboxError::InvalidArgument(_))
        ));
    }

    #[test]
    fn run_on_directory_produces_report_and_outputs() {
        let dir = TempDir::new();
        // 两张纯色大图：PNG 本身很小，用极小的目标迫使重编码。
        for name in ["one.png", "two.png"] {
            let image = RgbImage::from_fn(128, 128, |x, y| {
                Rgb([(x % 256) as u8, (y % 256) as u8, ((x + y) % 256) as u8])
            });
            image.save(dir.join(name)).unwrap();
        }

        let ctx = RunContext {
            target: Some(dir.path().to_path_buf()),
            options: serde_json::json!({
                "max_size_bytes": 8 * 1024,
                "recursive": false,
                "delete_source": false,
            }),
        };
        let report = ImageCompressTool::new().run(ctx).unwrap();
        assert!(report.ok, "{} / {:?}", report.message, report.details);
        assert!(report.message.contains("成功 2 张"));
        assert!(report.details.iter().any(|line| line.contains("合计")));
        // 两张原图都还在，且生成了「_压缩」副本。
        assert!(dir.join("one.png").exists());
        assert!(dir.join("two.png").exists());
        let outputs: Vec<PathBuf> = fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.file_name().unwrap().to_string_lossy().contains("_压缩"))
            .collect();
        assert_eq!(outputs.len(), 2);
        for output in outputs {
            assert!(fs::metadata(&output).unwrap().len() <= 8 * 1024);
        }
    }

    #[test]
    fn run_reports_partial_failure() {
        let dir = TempDir::new();
        let image = RgbImage::from_fn(128, 128, |x, y| {
            Rgb([(x % 256) as u8, (y % 256) as u8, ((x + y) % 256) as u8])
        });
        image.save(dir.join("good.png")).unwrap();
        // 大于目标体积的损坏文件：会进入解码流程并失败。
        fs::write(dir.join("bad.png"), vec![0u8; 9 * 1024]).unwrap();

        let ctx = RunContext {
            target: Some(dir.path().to_path_buf()),
            options: serde_json::json!({ "max_size_bytes": 8 * 1024 }),
        };
        let report = ImageCompressTool::new().run(ctx).unwrap();
        assert!(!report.ok);
        assert!(report.message.contains("成功 1 张"), "{}", report.message);
        assert!(report.message.contains("失败 1 张"), "{}", report.message);
    }

    #[test]
    fn run_with_no_images_reports_friendly_message() {
        let dir = TempDir::new();
        let ctx = RunContext {
            target: Some(dir.path().to_path_buf()),
            options: serde_json::json!({}),
        };
        let report = ImageCompressTool::new().run(ctx).unwrap();
        assert!(report.ok);
        assert!(report.message.contains("没有找到可处理的图片"));
    }
}
