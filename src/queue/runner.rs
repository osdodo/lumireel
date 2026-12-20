//! Automation pipeline helpers: project scaffolding, smart cover extraction + 9:16 / 16:9
//! adaptation, agent brief generation, and PTY command construction.

use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use anyhow::{Context as _, Result, anyhow, bail};

use crate::{
    library::{self, Project},
    platform,
    queue::{PublishPlatform, VideoTask},
    server::ServerHandle,
    terminal::{TermSize, TermSpec, status::agent_id_from_command},
};

/// Result of the automatic cover generation stage.
#[derive(Clone, Debug)]
pub struct GeneratedCovers {
    pub vertical_9x16: PathBuf,
    pub horizontal_16x9: PathBuf,
}

/// Create a unique lumireel project directory for `task`, assign its optional group,
/// and write `.reel/task.md` + `.reel/task.json` for the production agent.
pub fn scaffold_project(library_dir: &Path, task: &VideoTask) -> Result<Project> {
    let base_slug = library::slugify(&task.title);
    let mut candidate = base_slug.clone();
    let mut suffix = 2usize;
    while library_dir.join(&candidate).exists() {
        candidate = format!("{base_slug}-{suffix}");
        suffix += 1;
    }
    let project = library::create_project(library_dir, &candidate, false)?;
    if let Some(group) = task.group.as_deref() {
        let _ = library::set_group(&project.path, Some(group));
    }
    if let Some(agent) = task
        .agent
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let _ = library::save_agent(&project.path, agent);
    }
    write_production_brief(&project.path, task)?;
    Ok(project)
}

/// Write `.reel/task.md` and `.reel/task.json` so the production agent has the full brief
/// and exact `reel task` reporting instructions.
pub fn write_production_brief(project_dir: &Path, task: &VideoTask) -> Result<PathBuf> {
    let reel_dir = project_dir.join(".reel");
    fs::create_dir_all(&reel_dir)?;
    fs::write(
        reel_dir.join("task.json"),
        serde_json::to_vec_pretty(task)?,
    )?;

    let brief = format!(
        "# 视频制作任务：{title}\n\
         \n\
         - 任务 ID：`{id}`（已注入环境变量 `LUMIREEL_TASK_ID`）\n\
         - 使用技能：`{skill}`\n\
         - 视频类型：{genre}\n\
         - 目标画幅：{aspect}\n\
         - 预计时长：{duration}\n\
         \n\
         ## 详细要求 / 提示词\n\
         \n\
         {prompt}\n\
         \n\
         ## 自动化执行协议（必须遵守）\n\
         \n\
         1. 请先遵循当前项目的 `AGENTS.md` 以及已安装的 `{skill}` skill 规范完成制作。\n\
         2. 关键节点请上报进度，界面会实时展示：\n\
            ```bash\n\
            reel task progress --step \"正在核实素材与撰写分镜\" --percent 25\n\
            reel task progress --step \"正在生成配音与画面\" --percent 55\n\
            reel task progress --step \"正在执行 reel peek 校验\" --percent 85\n\
            ```\n\
         3. 在**非付费/无合规风险**的步骤尽量连续推进，不要中途反复停下询问；但如果遇到以下阻塞情况，请立刻调用阻塞命令通知用户，然后等待用户指示：\n\
            - 需要付费生成视频额度确认、缺少必要 API Key、需要用户提供私有素材或存在事实/合规疑虑：\n\
              ```bash\n\
              reel task block --kind confirm --reason \"<具体说明需要用户处理什么>\"\n\
              ```\n\
         4. 制作完成后务必运行 `reel peek` 检查画面（首帧精彩不黑屏、主体/标题/字幕水平居中、无错位/报错），修复到干净为止。\n\
         5. **不要手动运行 `reel render` 或上传发布**（Lumireel 队列会在下一步自动导出 MP4、由 Agent 专项生成并验收 9:16/16:9 封面并上传保存草稿）。\n\
         6. 全部制作与 `reel peek` 检查通过后，运行以下命令通知队列进入导出阶段：\n\
            ```bash\n\
            reel task done --stage producing --message \"视频制作与校验完成\"\n\
            ```\n",
        title = task.title,
        id = task.id,
        skill = task.skill,
        genre = if task.genre.is_empty() {
            "默认"
        } else {
            &task.genre
        },
        aspect = task.aspect,
        duration = if task.duration_hint.is_empty() {
            "按内容自然控制"
        } else {
            &task.duration_hint
        },
        prompt = task.prompt,
    );
    let path = reel_dir.join("task.md");
    fs::write(&path, brief)?;
    Ok(path)
}

/// Write `.reel/cover_task.md` instructing the cover agent to create clean, aesthetically strong
/// 9:16 and 16:9 covers where all text and key visual elements stay 100% visible inside safe margins.
pub fn write_cover_brief(
    project_dir: &Path,
    task: &VideoTask,
    has_image_service: bool,
) -> Result<PathBuf> {
    let reel_dir = project_dir.join(".reel");
    let publish_dir = reel_dir.join("publish");
    fs::create_dir_all(&publish_dir)?;

    let vertical_path = publish_dir.join("cover-9x16.png");
    let horizontal_path = publish_dir.join("cover-16x9.png");
    let root_cover_path = project_dir.join("cover.png");
    let image_hint = if has_image_service {
        "- 当前已配置生图服务（`reel image` 可直接使用），优先用于生成高质感主视觉底图或海报。"
    } else {
        "- 当前未配置 `reel image` 生图服务，请优先选用项目 `assets/` 中最清晰的高清视觉素材或用 HTML/Canvas 渲染高质感海报背景，切勿直接截一张带残缺字幕的粗糙视频帧凑数。"
    };

    let brief = format!(
        "# 视频封面生成任务：{title}\n\
         \n\
         - 任务 ID：`{id}`（已注入环境变量 `LUMIREEL_TASK_ID`）\n\
         - 视频类型：{genre}\n\
         - 主画幅：{aspect}\n\
         - 简介：{summary}\n\
         {image_hint}\n\
         \n\
         ## 目标输出文件（必须生成两个独立构图版本）\n\
         \n\
         1. **9:16 竖版封面（1080×1920）**：`{vertical}`\n\
         2. **16:9 横版封面（1920×1080）**：`{horizontal}`\n\
         3. **项目主封面副本**：将主画幅对应的那张封面复制到 `{root_cover}`\n\
         \n\
         ## 封面核心要求（生成封面，注意要全部显示！）\n\
         \n\
         1. **全部显示、绝不超出、绝不裁切**：\n\
            - 所有标题文字、副标题、关键视觉主体必须 **100% 完整显示在画面中央安全区域内**。\n\
            - 四周至少保留 **12%–15% 的安全留白边距**（竖版上下额外避开平台 UI 遮挡区），严禁任何文字贴边、超出画布、折行被截断或被画面边缘裁切。\n\
            - 9:16 与 16:9 必须按各自画幅比例独立排版构图，**严禁把竖图粗暴拉伸或硬裁成横图**，也不要做廉价的模糊大黑边拼接。\n\
         2. **高级审美与清晰层次**：\n\
            - 先查看项目 `index.html`、分镜与 `assets/` 素材，让封面色调、构图与视频内容高度统一。\n\
            - 封面主标题精炼有力（建议 **6–14 个汉字**，分 1–2 行，字号醒目但宁可稍留呼吸感也绝不撑爆行宽），可配简短副标或亮点数字；文字区叠加柔和渐变暗角或半透明衬底，确保极高可读性。\n\
            - 整体追求电影海报 / 精品专栏封面质感：主体聚焦明确、光影有层次、配色克制高级、无杂乱贴纸和低质描边。\n\
         3. **推荐生成流程（最稳、字体最锐利、绝不乱码）**：\n\
            - **优先方案**：先用 `reel image` 生成**不含任何文字**的高质感电影级主视觉底图（分别适配 9:16 与 16:9，提示词强调「主体构图居中、顶部/底部留出简洁标题呼吸空间、无文字无水印」），再用精准测量字宽与安全边距的 HTML/CSS（或 Pillow / Canvas / 无头浏览器截图）将清晰锐利的中文标题排版合成到 `1080×1920` 与 `1920×1080` PNG 上。\n\
            - **备选方案**：若直接用 `reel image` 生成带字封面，提示词必须明确写清「生成封面，注意所有中文标题文字完整显示在画面安全区域内，四周留白充足，绝不超出边缘、不裁切、无错别字」。\n\
         4. **强制看图验收（非常关键！）**：\n\
            - 生成完成后，**必须亲自查看 `{vertical}` 和 `{horizontal}` 两张图片**，逐项确认：\n\
              - 尺寸与比例正确（9:16 与 16:9）；\n\
              - **所有文字全部完整显示**，无任何字符溢出、贴边、重叠或错别字；\n\
              - 构图与配色高级美观、清晰抓人眼球。\n\
            - 如果发现任何文字超出、模糊、错字或不好看，**必须立刻修正并重新生成**，直到两张封面都满意为止。\n\
         5. **验收通过后上报完成**：\n\
            ```bash\n\
            reel task done --stage cover --message \"9:16 与 16:9 封面已生成并校验\"\n\
            ```\n",
        title = task.title,
        id = task.id,
        genre = if task.genre.is_empty() {
            "默认"
        } else {
            &task.genre
        },
        aspect = task.aspect,
        summary = if task.summary.is_empty() {
            &task.title
        } else {
            &task.summary
        },
        image_hint = image_hint,
        vertical = vertical_path.display(),
        horizontal = horizontal_path.display(),
        root_cover = root_cover_path.display(),
    );
    let path = reel_dir.join("cover_task.md");
    fs::write(&path, brief)?;
    Ok(path)
}

/// Collect agent-generated covers from `.reel/publish/` (and project root), safely filling any
/// missing aspect variant without ever cropping text or edges.
pub fn collect_generated_covers(project_dir: &Path, mp4_path: &Path) -> Result<GeneratedCovers> {
    let publish_dir = project_dir.join(".reel").join("publish");
    fs::create_dir_all(&publish_dir)?;
    let vertical_9x16 = publish_dir.join("cover-9x16.png");
    let horizontal_16x9 = publish_dir.join("cover-16x9.png");

    let has_v = vertical_9x16.is_file();
    let has_h = horizontal_16x9.is_file();

    if has_v && has_h {
        let root_cover = project_dir.join("cover.png");
        if !root_cover.is_file() {
            let _ = fs::copy(&vertical_9x16, &root_cover);
        }
        return Ok(GeneratedCovers {
            vertical_9x16,
            horizontal_16x9,
        });
    }

    if has_v && !has_h {
        adapt_cover_fit_inside(&vertical_9x16, &horizontal_16x9, 1920, 1080)?;
        let root_cover = project_dir.join("cover.png");
        if !root_cover.is_file() {
            let _ = fs::copy(&vertical_9x16, &root_cover);
        }
        return Ok(GeneratedCovers {
            vertical_9x16,
            horizontal_16x9,
        });
    }

    if has_h && !has_v {
        adapt_cover_fit_inside(&horizontal_16x9, &vertical_9x16, 1080, 1920)?;
        let root_cover = project_dir.join("cover.png");
        if !root_cover.is_file() {
            let _ = fs::copy(&horizontal_16x9, &root_cover);
        }
        return Ok(GeneratedCovers {
            vertical_9x16,
            horizontal_16x9,
        });
    }

    // Neither variant was written yet — fall back to safe non-cropping cover generation.
    generate_covers(project_dir, mp4_path)
}

/// Write `.reel/upload_task.md` instructing the upload agent to drive `lumireel-publish` +
/// `ego-browser` and STRICTLY save drafts (never publish).
pub fn write_upload_brief(project_dir: &Path, task: &VideoTask) -> Result<PathBuf> {
    let reel_dir = project_dir.join(".reel");
    fs::create_dir_all(&reel_dir)?;
    let pending: Vec<PublishPlatform> = task
        .publish_platforms
        .iter()
        .copied()
        .filter(|p| !task.outputs.uploaded_drafts.contains(p))
        .collect();
    let platform_list = pending
        .iter()
        .map(|p| match p {
            PublishPlatform::WechatChannels => "- `wechat_channels`（微信视频号）",
            PublishPlatform::Bilibili => "- `bilibili`（哔哩哔哩 B站）",
            PublishPlatform::Douyin => "- `douyin`（抖音）",
            PublishPlatform::Xiaohongshu => "- `xiaohongshu`（小红书：`https://creator.xiaohongshu.com/publish/publish`，上传视频、填写标题 ≤20 字与正文 `#话题`、上传竖版封面 `cover-9x16.png`，仅点击「暂存离开 / 存草稿」，严禁点击发布）",
        })
        .collect::<Vec<_>>()
        .join("\n");

    let mp4 = task
        .outputs
        .mp4_path
        .as_ref()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| {
            project_dir
                .join(format!(
                    "{}.mp4",
                    task.project_name.as_deref().unwrap_or("video")
                ))
                .display()
                .to_string()
        });
    let cover_v = task
        .outputs
        .cover_vertical
        .as_ref()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| {
            project_dir
                .join(".reel/publish/cover-9x16.png")
                .display()
                .to_string()
        });
    let cover_h = task
        .outputs
        .cover_horizontal
        .as_ref()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| {
            project_dir
                .join(".reel/publish/cover-16x9.png")
                .display()
                .to_string()
        });

    let brief = format!(
        "# 自动上传保存草稿任务：{title}\n\
         \n\
         - 任务 ID：`{id}`\n\
         - 成片文件：`{mp4}`\n\
         - 竖版封面（9:16）：`{cover_v}`\n\
         - 横版封面（16:9）：`{cover_h}`\n\
         \n\
         ## 目标平台（逐个平台执行）\n\
         {platform_list}\n\
         \n\
         ## 严格规则（必须遵守）\n\
         \n\
         1. 请遵循已安装的 `lumireel-publish` 和 `ego-browser` skill 完成上传流程。\n\
         2. **严禁自动发布！** 只执行：上传 MP4 → 按平台规范填写标题、简介、话题/标签 → 上传对应比例的封面（横版封面用 `cover-16x9.png`，竖版封面用 `cover-9x16.png`）→ **点击「保存草稿 / 存草稿」**（若页面无草稿按钮则留在已填好表单的页面，绝不能点击发表/立即投稿/发布）。\n\
         3. **遇到登录二维码、图形验证码、手机验证或无法处理的弹窗时**：\n\
            - 立刻调用 `ego-browser` 的 `handOff()`，并执行以下命令触发系统通知：\n\
              ```bash\n\
              reel task block --kind login --reason \"<平台名> 需要扫码登录或验证\"\n\
              ```\n\
            - 等待用户在浏览器中完成登录后继续。\n\
         4. 每完成一个平台的草稿保存，立即上报：\n\
            ```bash\n\
            reel task done --stage uploading --platform <wechat_channels|bilibili|douyin|xiaohongshu>\n\
            ```\n\
         5. 所有目标平台都保存草稿后，执行最终完成命令：\n\
            ```bash\n\
            reel task done --stage uploading --message \"所有平台草稿已保存\"\n\
            ```\n",
        title = task.title,
        id = task.id,
        mp4 = mp4,
        cover_v = cover_v,
        cover_h = cover_h,
        platform_list = platform_list,
    );
    let path = reel_dir.join("upload_task.md");
    fs::write(&path, brief)?;
    Ok(path)
}

/// Extract the best non-black frame from `mp4_path` (or reuse an existing root cover image)
/// and generate both 9:16 (1080×1920) and 16:9 (1920×1080) adapted covers in `.reel/publish/`.
pub fn generate_covers(project_dir: &Path, mp4_path: &Path) -> Result<GeneratedCovers> {
    let publish_dir = project_dir.join(".reel").join("publish");
    fs::create_dir_all(&publish_dir)?;

    let source_image = match find_existing_root_cover(project_dir) {
        Some(existing) => existing,
        None => extract_smart_frame(mp4_path, &publish_dir)?,
    };

    let (src_w, src_h) = image_dimensions(&source_image).unwrap_or((1080, 1920));
    let vertical_9x16 = publish_dir.join("cover-9x16.png");
    let horizontal_16x9 = publish_dir.join("cover-16x9.png");

    // Always fit the full image inside the target canvas (`decrease`) so text and subjects are
    // never cropped off the edges.
    adapt_cover_fit_inside(&source_image, &vertical_9x16, 1080, 1920)?;
    adapt_cover_fit_inside(&source_image, &horizontal_16x9, 1920, 1080)?;

    // Also place a primary `cover.png` in the project root if none existed yet, so the user
    // and `lumireel-publish` can find it immediately.
    let root_cover = project_dir.join("cover.png");
    if find_existing_root_cover(project_dir).is_none() {
        let preferred = if src_h >= src_w {
            &vertical_9x16
        } else {
            &horizontal_16x9
        };
        let _ = fs::copy(preferred, &root_cover);
    }

    Ok(GeneratedCovers {
        vertical_9x16,
        horizontal_16x9,
    })
}

/// Fit `src` completely inside `target_w x target_h` without ever cropping edges or text.
/// If aspect ratios match closely, scale directly; otherwise center over a subtly darkened
/// blurred backdrop of the same image.
fn adapt_cover_fit_inside(
    src: &Path,
    dst: &Path,
    target_w: u32,
    target_h: u32,
) -> Result<()> {
    let (src_w, src_h) = image_dimensions(src).unwrap_or((target_w, target_h));
    let src_ratio = src_w as f64 / src_h.max(1) as f64;
    let dst_ratio = target_w as f64 / target_h.max(1) as f64;
    let close_ratio = (src_ratio - dst_ratio).abs() / dst_ratio < 0.03;

    if close_ratio {
        let filter = format!(
            "scale={target_w}:{target_h}:force_original_aspect_ratio=decrease:flags=lanczos,\
             pad={target_w}:{target_h}:(ow-iw)/2:(oh-ih)/2:color=black"
        );
        run_cover_filter(src, dst, &filter, false)
    } else {
        let filter = format!(
            "[0]scale={target_w}:{target_h}:force_original_aspect_ratio=increase,\
             crop={target_w}:{target_h},boxblur=30,eq=brightness=-0.16[bg];\
             [0]scale={target_w}:{target_h}:force_original_aspect_ratio=decrease:flags=lanczos[fg];\
             [bg][fg]overlay=(W-w)/2:(H-h)/2"
        );
        run_cover_filter(src, dst, &filter, true)
    }
}

fn find_existing_root_cover(project_dir: &Path) -> Option<PathBuf> {
    let entries = fs::read_dir(project_dir).ok()?;
    let mut covers = Vec::new();
    let mut other_images = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with('.') {
            continue;
        }
        let lower = name.to_ascii_lowercase();
        let is_img = lower.ends_with(".png")
            || lower.ends_with(".jpg")
            || lower.ends_with(".jpeg")
            || lower.ends_with(".webp");
        if !is_img {
            continue;
        }
        if lower.contains("cover") || name.contains("封面") {
            covers.push(path);
        } else {
            other_images.push(path);
        }
    }
    covers.into_iter().next().or_else(|| other_images.into_iter().next())
}

/// Sample several timestamps from `mp4_path` and pick the clearest non-black frame.
fn extract_smart_frame(mp4_path: &Path, publish_dir: &Path) -> Result<PathBuf> {
    if !mp4_path.is_file() {
        bail!("exported video not found: {}", mp4_path.display());
    }
    let duration = probe_duration(mp4_path).unwrap_or(5.0).max(0.5);
    let timestamps = candidate_timestamps(duration);

    let mut best_path: Option<PathBuf> = None;
    let mut best_score = f64::NEG_INFINITY;

    for (idx, ts) in timestamps.iter().enumerate() {
        let out = publish_dir.join(format!("candidate-{idx}.png"));
        let status = Command::new("ffmpeg")
            .args([
                "-y",
                "-ss",
                &format!("{ts:.3}"),
                "-i",
                &mp4_path.to_string_lossy(),
                "-frames:v",
                "1",
                &out.to_string_lossy(),
            ])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .context("running ffmpeg to extract cover frame")?;
        if !status.success() || !out.is_file() {
            continue;
        }
        let score = score_png_frame(&out).unwrap_or(0.0);
        if score > best_score {
            best_score = score;
            best_path = Some(out);
        }
    }

    let chosen = best_path.ok_or_else(|| anyhow!("ffmpeg could not extract any cover frame"))?;
    let raw = publish_dir.join("cover-raw.png");
    fs::copy(&chosen, &raw)?;
    for idx in 0..timestamps.len() {
        let _ = fs::remove_file(publish_dir.join(format!("candidate-{idx}.png")));
    }
    Ok(raw)
}

/// Candidate timestamps biased toward the opening hook (which is designed to be visually striking)
/// plus mid-video fallbacks.
pub fn candidate_timestamps(duration: f64) -> Vec<f64> {
    let max_t = (duration - 0.1).max(0.0);
    let raw = [
        (1.0_f64).min(max_t),
        (duration * 0.18).min(max_t),
        (duration * 0.45).min(max_t),
        (duration * 0.72).min(max_t),
    ];
    let mut out = Vec::new();
    for t in raw {
        if out.iter().all(|prev: &f64| (*prev - t).abs() > 0.25) {
            out.push(t);
        }
    }
    if out.is_empty() {
        out.push(0.0);
    }
    out
}

fn probe_duration(mp4_path: &Path) -> Option<f64> {
    let output = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-show_entries",
            "format=duration",
            "-of",
            "default=noprint_wrappers=1:nokey=1",
            &mp4_path.to_string_lossy(),
        ])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    String::from_utf8_lossy(&output.stdout)
        .trim()
        .parse::<f64>()
        .ok()
        .filter(|d| d.is_finite() && *d > 0.0)
}

/// Score a PNG frame: penalize near-black / near-white flat frames and reward contrast + mid-tone exposure.
fn score_png_frame(path: &Path) -> Result<f64> {
    let img = image::open(path)?.to_rgb8();
    let (w, h) = img.dimensions();
    if w == 0 || h == 0 {
        return Ok(0.0);
    }
    let step_x = (w / 48).max(1);
    let step_y = (h / 48).max(1);
    let mut sum = 0.0f64;
    let mut sum_sq = 0.0f64;
    let mut count = 0.0f64;
    let mut y = 0;
    while y < h {
        let mut x = 0;
        while x < w {
            let p = img.get_pixel(x, y).0;
            let lum = 0.299 * p[0] as f64 + 0.587 * p[1] as f64 + 0.114 * p[2] as f64;
            sum += lum;
            sum_sq += lum * lum;
            count += 1.0;
            x += step_x;
        }
        y += step_y;
    }
    if count == 0.0 {
        return Ok(0.0);
    }
    let mean = sum / count;
    let variance = (sum_sq / count - mean * mean).max(0.0);
    let stddev = variance.sqrt();
    // Avoid pure-black (<18) or blown-out (>242) frames; prefer rich contrast.
    let exposure_penalty = if mean < 18.0 || mean > 242.0 {
        -100.0
    } else {
        -((mean - 125.0).abs() * 0.2)
    };
    Ok(stddev + exposure_penalty)
}

fn image_dimensions(path: &Path) -> Option<(u32, u32)> {
    image::image_dimensions(path).ok()
}

fn run_cover_filter(src: &Path, dst: &Path, filter: &str, complex: bool) -> Result<()> {
    let flag = if complex { "-filter_complex" } else { "-vf" };
    let output = Command::new("ffmpeg")
        .args([
            "-y",
            "-i",
            &src.to_string_lossy(),
            flag,
            filter,
            "-frames:v",
            "1",
            &dst.to_string_lossy(),
        ])
        .output()
        .context("running ffmpeg to build adapted cover")?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!(
            "ffmpeg cover filter failed: {}",
            stderr.lines().last().unwrap_or("unknown error")
        );
    }
    Ok(())
}

/// Build a [`TermSpec`] with lumireel's control API environment variables and `reel` on `PATH`.
pub fn build_term_spec(
    server: &ServerHandle,
    dir: &Path,
    command: &str,
    task_id: Option<&str>,
) -> TermSpec {
    let mut spec = TermSpec::shell(dir, TermSize::new(100, 30));
    spec.args = platform::shell_arguments(command.trim());
    let bin_dir = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf))
        .unwrap_or_default();
    let path = platform::prepend_path(&bin_dir, std::env::var_os("PATH").as_deref());
    spec.env = vec![
        ("COLORTERM".into(), "truecolor".into()),
        ("LUMIREEL_URL".into(), server.base_url.clone()),
        ("LUMIREEL_TOKEN".into(), server.token.clone()),
        ("LUMIREEL_PROJECT".into(), dir.display().to_string()),
        ("PATH".into(), path.to_string_lossy().into_owned()),
        ("LUMIREEL_BIN".into(), bin_dir.display().to_string()),
    ];
    if let Some(id) = task_id {
        spec.env.push(("LUMIREEL_TASK_ID".into(), id.to_string()));
    }
    spec
}

/// Construct the launch command for a worker agent with a short initial instruction.
/// Returns `(shell_command, needs_pty_submit)` — for agents that accept an initial prompt on the
/// command line (`claude`, `pi`, `codex` positionally; `agy` via `--prompt-interactive`;
/// `opencode` via `--prompt`) it is passed directly so slow TUI startups never miss a timed PTY
/// paste. Custom / unknown commands fall back to submitting into the PTY once the TUI starts.
pub fn worker_launch_command(base_command: &str, instruction: &str) -> (String, bool) {
    let trimmed = base_command.trim();
    match agent_id_from_command(trimmed) {
        Some("claude" | "pi" | "codex") => {
            let quoted = platform::quote_shell_word(instruction);
            (format!("{trimmed} {quoted}"), false)
        }
        Some("antigravity") => {
            let quoted = platform::quote_shell_word(instruction);
            (format!("{trimmed} --prompt-interactive {quoted}"), false)
        }
        Some("opencode") => {
            let quoted = platform::quote_shell_word(instruction);
            (format!("{trimmed} --prompt {quoted}"), false)
        }
        _ => (trimmed.to_string(), true),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn candidate_timestamps_deduplicates_short_videos() {
        let short = candidate_timestamps(0.5);
        assert!(!short.is_empty());
        assert!(short.len() <= 2);

        let normal = candidate_timestamps(45.0);
        assert_eq!(normal.len(), 4);
    }

    #[test]
    fn worker_launch_command_passes_initial_prompt_on_cli_for_known_agents() {
        let (cmd, submit) = worker_launch_command("claude", "请阅读 .reel/task.md");
        assert!(!submit);
        assert!(cmd.starts_with("claude "));
        assert!(cmd.contains(".reel/task.md"));

        let (cmd, submit) = worker_launch_command("agy", "请阅读 .reel/task.md");
        assert!(!submit);
        assert!(cmd.starts_with("agy --prompt-interactive "));
        assert!(cmd.contains(".reel/task.md"));

        let (cmd, submit) = worker_launch_command("agy --model pro", "请阅读 .reel/task.md");
        assert!(!submit);
        assert!(cmd.starts_with("agy --model pro --prompt-interactive "));
        assert!(cmd.contains(".reel/task.md"));

        let (cmd, submit) = worker_launch_command("opencode", "请阅读 .reel/task.md");
        assert!(!submit);
        assert!(cmd.starts_with("opencode --prompt "));
        assert!(cmd.contains(".reel/task.md"));

        let (cmd, submit) = worker_launch_command("$SHELL", "请阅读 .reel/task.md");
        assert!(submit);
        assert_eq!(cmd, "$SHELL");
    }
}
