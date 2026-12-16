# 批量图片压缩（tool-image-compress）

把图片文件或整个目录里的图片压缩到指定大小以内（如 3 MB、5 MB）。实现 `toolbox_core::Tool`，工具 id 为 `image-compress`。

## 功能与规则

- **输入**：`RunContext.options.paths`（字符串数组，文件或目录可混合）与 `ctx.target`（单个路径）。两者合并后按规范化路径去重、排序；路径为空时返回参数错误。
- **目录**：默认只处理当前层；`recursive = true` 时递归子目录。跳过符号链接（避免目录环）。
- **支持的源扩展名**：jpg / jpeg / png / bmp / webp / gif / tif / tiff / ico / qoi / tga / pnm / hdr / dds / ff。
- **已达标**：原文件 ≤ 目标大小时直接跳过，不重新编码，避免无谓的画质损失。
- **输出位置与命名**：与原图同目录，主文件名 + `_压缩`；同名已存在时依次追加 ` (1)`、` (2)`……**绝不覆盖已有文件**。
- **输出格式**：JPEG 源 → JPEG；PNG 源 → PNG；其它格式有 alpha → PNG，无 alpha → JPEG。
- **压缩策略**：
  - JPEG：在 `[min_quality, max_quality]` 内二分查找能达标的**最高**质量；最低质量仍超标时按体积比例等比缩小分辨率，再重复搜索。
  - PNG：先用最高压缩级别做无损编码；仍超标才等比缩小分辨率（不做调色板量化、不转有损格式）。
- **批量容错**：单个文件失败不中断整批；报告逐条列出成功 / 跳过 / 失败及原因。

## 颜色保真（为什么不会偏色）

- **保留 ICC 色彩配置**（JPEG APP2 / PNG iCCP）：像素仍按原色彩空间解释，不会因为重编码而被当成 sRGB。若 ICC 声明的色彩空间与输出像素不一致（例如 CMYK 配置配 RGB 输出），会**丢弃该配置并提示**，避免查看器按错误配置解释而偏色。
- **保留 EXIF**（含 Orientation）：图片不会被意外旋转；元数据由 `image` 0.25 的编解码器原样写回。
- **只走一条像素路径**：解码 → 编码，不灰度化、不做色彩空间转换、不做调色板量化。
- **PNG 保持原位深**（8 / 16 位）与 alpha；缩放统一使用 Lanczos3 高质量重采样。
- **JPEG 优先保画质**：质量搜索取「能达标的最高值」，而不是固定低质量。
- **多帧保护**：GIF / 多页 TIFF / ICO / DDS / 动画 WebP / APNG 只解码第一帧；即使勾选「删除原图」也会保留原文件并提示，避免丢失其它帧。

## 配置键

| 键 | 类型 | 默认值 | 说明 |
| --- | --- | --- | --- |
| `max_size_mb` | number | `3` | 目标上限（MB，1 MB = 1024 × 1024 字节）；也接受 `target_size_mb` |
| `max_size_bytes` | u64 | 无 | 直接指定字节数，优先于 MB |
| `recursive` | bool | `false` | 目录是否递归处理子文件夹 |
| `delete_source` | bool | `false` | 成功后删除原图（不可逆；也接受 `delete_original`） |
| `min_quality` | u8 | `40` | JPEG 质量下限；再低就宁可缩小分辨率 |
| `max_quality` | u8 | `95` | JPEG 质量上限 |

## 安全流程

单个文件按以下顺序执行：

1. 解码并压到目标体积；
2. 校验输出：体积 ≤ 目标、能完整解码、尺寸与预期一致；
3. 在同目录独占创建隐藏临时文件 `.imgcompress-<pid>-<时间戳>-<序号>.tmp`；
4. 写入、`flush` 并 `sync_all`；
5. 用**硬链接**发布成最终文件名（目标已存在时原子失败，绝不覆盖）；文件系统不支持硬链接时才退回 `rename`；
6. **只有以上全部成功**且 `delete_source = true`，才删除原图（多帧/动图除外）。

任何一步失败都会清理临时文件、保留原图，原因写入报告。进程被强制结束或断电时可能遗留隐藏的 `.tmp` 文件，可安全手动删除。

## 已知限制

- 解码像素数上限约 2.68 亿（`MAX_PIXELS`），超过会直接报错，避免异常大图耗尽内存。
- 大图 + 很小的目标体积可能需要多轮编码（PNG 每轮都是最高压缩），耗时可能较长。
- 动图/多帧图片只压缩第一帧（原文件保留）。
- 跨格式输出（如 WebP → PNG）时，只要 ICC 色彩空间与输出像素一致仍会保留（JPEG 写 APP2、PNG 写 iCCP）；不一致时才丢弃并提示。

## 实测记录

2026-12-16，把 `C:\Users\jerry\Downloads\test` 的 5 张 PNG（2.38–3.55 MB，RGB8）复制到临时目录，目标 3 MB：

- 4 张成功，输出 2.93 MB / 3.00 MB / 3.00 MB / 2.81 MB（均 ≤ 3 MB）；其中 1 张从 1344×1792 缩到 1265×1686，其余保持原分辨率；
- 1 张 2.27 MB 已达标，跳过未改动；
- 输出均为 PNG，原文件全部保留。

## 编译与验证

从仓库根目录执行（不要直接调用 `cargo`，脚本会注入 MSVC / Windows SDK 环境）：

```powershell
# 只检查本 crate
powershell -ExecutionPolicy Bypass -File scripts\cargo.ps1 check -p tool-image-compress

# 运行本 crate 的单元测试（含真实编码/解码、ICC/EXIF 往返、临时目录完整流程）
powershell -ExecutionPolicy Bypass -File scripts\cargo.ps1 test -p tool-image-compress

# 对真实图片或目录手动验证（默认 3 MB、不递归、不删原图）
powershell -ExecutionPolicy Bypass -File scripts\cargo.ps1 run -p tool-image-compress --example compress_dir -- <图片或目录...> --mb 3
```

> 新增 crate 还需在根 `Cargo.toml` 的 `workspace.members` / `workspace.dependencies` 登记，并在 `src-tauri/src/lib.rs::build_registry` 注册；本 crate 的写入范围仅限自身目录。
