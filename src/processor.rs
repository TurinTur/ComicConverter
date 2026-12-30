use crate::image_engine::ImageEngine;
use rayon::prelude::*;
use regex::Regex;
use std::collections::HashSet;
use std::fs;
use std::io::{self, Write};
#[cfg(windows)]
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;
use zip::write::SimpleFileOptions;
use zip::{ZipArchive, ZipWriter};

// Windows process creation flag: suppresses the console window for child processes.
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

pub struct ProcessorContext {
    pub source_items: Vec<String>,
    pub temp_folder: String,
    pub final_folder: String,
    pub fallback_7z: String,
    pub threads: usize,
    pub resize: String,
    pub quality: f32,
    pub fast: bool,
    pub delete_source: bool,
    pub copy_final: bool,
    pub trim_pages: bool,
    pub smart_trim_pages: bool,
    pub trim_min_size: f64,
    pub smart_trim_threshold: f64,
    pub smart_trim_tolerance: f64,
    pub zip_mode: String,
    pub delete_temp: bool,
    pub include_range_in_name: bool,
}

pub struct ProgressReport {
    pub percentage: usize,
    pub message: String,
}

// Only remove directories we successfully created ourselves.
pub(crate) struct Workspace {
    pub path: PathBuf,
    cleanup: bool,
}
impl Workspace {
    pub fn create(base: &Path) -> Result<Self, String> {
        fs::create_dir_all(base).map_err(|e| format!("{}: {e}", base.display()))?;
        for i in 0..10000 {
            let path = base.join(format!("cc-{}-{i}", std::process::id()));
            match fs::create_dir(&path) {
                Ok(()) => {
                    return Ok(Self {
                        path,
                        cleanup: true,
                    });
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(format!("{}: {e}", path.display())),
            }
        }
        Err("Could not allocate a unique working directory".into())
    }
}
impl Drop for Workspace {
    fn drop(&mut self) {
        if self.cleanup {
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}

#[derive(Default)]
struct Plan {
    pages: Vec<(PathBuf, PathBuf)>,
    archives: Vec<(PathBuf, PathBuf)>,
    names: HashSet<String>,
    originals: Vec<PathBuf>,
    folders: Vec<PathBuf>,
    initial_size: u64,
    skipped_files: bool,
}

impl Plan {
    // Reserve names before starting any parallel work, including on Windows.
    fn reserve(&mut self, path: PathBuf) -> PathBuf {
        let mut candidate = path.clone();
        let mut n = 1;
        while !self
            .names
            .insert(candidate.to_string_lossy().to_lowercase())
        {
            let stem = path.file_stem().unwrap_or_default().to_string_lossy();
            candidate = path.with_file_name(format!("{stem}_{n:03}"));
            if let Some(ext) = path.extension() {
                let mut name = candidate.into_os_string();
                name.push(".");
                name.push(ext);
                candidate = name.into();
            }
            n += 1;
        }
        candidate
    }

    // A folder containing only archives doesn't need an empty output CBZ of its own.
    fn collect(
        &mut self,
        root: &Path,
        output: &Path,
        extracted: Option<&Path>,
    ) -> Result<(), String> {
        let start = (self.pages.len(), self.archives.len());
        let folder = root.is_dir();
        let mut target = None;
        for entry in walkdir::WalkDir::new(root)
            .sort_by_file_name()
            .follow_root_links(false)
        {
            let entry = entry.map_err(|e| e.to_string())?;
            let file = entry.path();
            if entry.file_type().is_dir() {
                if extracted.is_some() {
                    self.folders.push(file.to_owned());
                }
                continue;
            }
            if !entry.file_type().is_file() {
                return Err(format!(
                    "Unsupported link or special file: {}",
                    file.display()
                ));
            }
            let ext = file
                .extension()
                .unwrap_or_default()
                .to_string_lossy()
                .to_ascii_lowercase();
            if extracted.is_some() {
                self.initial_size += entry.metadata().map_err(|e| e.to_string())?.len();
                self.originals.push(file.to_owned());
            }
            if matches!(ext.as_str(), "zip" | "cbz" | "cbr" | "rar" | "7z")
                && let Some(base) = extracted
            {
                let stem = file.file_stem().unwrap_or_default();
                if Path::new(stem).file_name().is_none() {
                    return Err(format!("Invalid archive name: {}", file.display()));
                }
                let dest = self.reserve(base.join(stem));
                self.archives.push((file.to_owned(), dest));
            } else if matches!(
                ext.as_str(),
                "jpg" | "jpeg" | "png" | "webp" | "bmp" | "gif"
            ) {
                let dest = if folder {
                    let name = root.file_name().ok_or("Select a named source folder")?;
                    let dir = target.get_or_insert_with(|| self.reserve(output.join(name)));
                    dir.join(file.strip_prefix(root).map_err(|e| e.to_string())?)
                } else {
                    output.join(entry.file_name())
                };
                let dest = self.reserve(dest.with_extension("webp"));
                self.pages.push((file.to_owned(), dest));
            } else {
                self.skipped_files = true;
            }
        }
        if start == (self.pages.len(), self.archives.len()) {
            return Err(format!("No supported pages found in {}", root.display()));
        }
        Ok(())
    }
}

pub struct PhaseTimings {
    pub extract_secs: f64,
    pub convert_secs: f64,
    pub archive_secs: f64,
}

pub struct ComicProcessor;

impl ComicProcessor {
    pub fn process(
        ctx: &ProcessorContext,
        progress_tx: std::sync::mpsc::Sender<ProgressReport>,
    ) -> Result<PhaseTimings, String> {
        let report = |pct: usize, msg: String| {
            let _ = progress_tx.send(ProgressReport {
                percentage: pct,
                message: msg,
            });
        };

        let start_time = Instant::now();
        report(0, "Process started...".to_string());

        if ctx.source_items.is_empty()
            || ctx.temp_folder.trim().is_empty()
            || (ctx.copy_final && ctx.final_folder.trim().is_empty())
        {
            return Err("Select sources and the required folders.".into());
        }
        if !(0.0..=100.0).contains(&ctx.quality)
            || !(0.0..=1.0).contains(&ctx.trim_min_size)
            || !(0.0..=1.0).contains(&ctx.smart_trim_threshold)
            || !(0.0..=100.0).contains(&ctx.smart_trim_tolerance)
        {
            return Err("Invalid quality or crop settings.".into());
        }
        let pct = ctx
            .resize
            .trim()
            .trim_end_matches('%')
            .trim()
            .parse::<f32>()
            .map_err(|_| "Enter a positive resize percentage")?;
        if !pct.is_finite() || pct <= 0.0 {
            return Err("Enter a positive resize percentage".into());
        }
        if !matches!(ctx.zip_mode.as_str(), "individual" | "single" | "none") {
            return Err("Select an output format".into());
        }
        let temp_path = Path::new(&ctx.temp_folder);
        let mut work = Workspace::create(temp_path)?;
        work.cleanup = ctx.delete_temp;
        let dest_dir = if ctx.copy_final {
            PathBuf::from(&ctx.final_folder)
        } else {
            temp_path
                .canonicalize()
                .map_err(|e| e.to_string())?
                .parent()
                .ok_or("Cannot write next to the root directory")?
                .to_owned()
        };
        fs::create_dir_all(&dest_dir).map_err(|e| format!("Cannot create output: {e}"))?;
        let dest_abs = dest_dir.canonicalize().map_err(|e| e.to_string())?;
        let work_abs = work.path.canonicalize().map_err(|e| e.to_string())?;
        if dest_abs.starts_with(&work_abs) {
            return Err("Output would be deleted during cleanup".into());
        }
        let output = work.path.join("pages");
        let extracted = work.path.join("input");
        let mut plan = Plan::default();
        for item in &ctx.source_items {
            let src = Path::new(item);
            let abs = src.canonicalize().map_err(|e| format!("{item}: {e}"))?;
            if src.is_dir() && (work_abs.starts_with(&abs) || dest_abs.starts_with(&abs)) {
                return Err(format!("Choose working and output folders outside {item}"));
            }
            plan.collect(src, &output, Some(&extracted))?;
        }
        let initial_size = plan.initial_size;
        report(
            0,
            format!("Initial size: {:.1} MiB", initial_size as f64 / 1048576.0),
        );
        let extract_start = Instant::now();
        report(5, "Extracting archives...".into());
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(ctx.threads.clamp(1, num_cpus::get() * 4))
            .build()
            .map_err(|e| e.to_string())?;
        pool.install(|| {
            plan.archives.par_iter().try_for_each(|(file, dir)| {
                Self::extract_archive(file, dir, &ctx.fallback_7z)
                    .map_err(|e| format!("Extraction failed for {}: {e}", file.display()))
            })
        })?;
        report(20, "Preparing page folders...".into());
        for (_, dir) in std::mem::take(&mut plan.archives) {
            plan.collect(&dir, &output, None)?;
        }
        let mut parents = HashSet::new();
        for (_, dest) in &plan.pages {
            if let Some(dir) = dest.parent()
                && parents.insert(dir)
            {
                fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
            }
        }
        let convert_start = Instant::now();
        report(25, "Converting images to WebP...".into());
        let failed_count = pool.install(|| Self::convert_images(ctx, &plan.pages, &report))?;
        report(
            80,
            format!("Conversion complete: {} pages", plan.pages.len()),
        );
        let archive_start = Instant::now();
        report(85, "Writing output...".into());
        let final_archive_size = Self::archive_results(ctx, &output, &dest_dir.to_string_lossy())?;
        let archive_secs = archive_start.elapsed().as_secs_f64();
        report(94, format!("Output folder: {}", dest_dir.display()));

        let mut size_report = format!(
            "Final converted size: {:.1} MiB",
            final_archive_size as f64 / 1048576.0
        );
        if initial_size > 0 && final_archive_size < initial_size {
            let reduction =
                ((initial_size as f64 - final_archive_size as f64) / initial_size as f64) * 100.0;
            size_report = format!("{}, {}% smaller", size_report, reduction.round());
        } else if initial_size > 0 && final_archive_size > initial_size {
            let increase =
                ((final_archive_size as f64 - initial_size as f64) / initial_size as f64) * 100.0;
            size_report = format!("{}, {}% size increase", size_report, increase.round());
        }
        report(95, size_report);

        if ctx.delete_source {
            if failed_count > 0 || plan.skipped_files {
                report(
                    98,
                    "WARNING: Unconverted or unsupported files. Keeping originals.".into(),
                );
            } else if final_archive_size < initial_size && final_archive_size > 0 {
                // Never recursively delete a source tree. New files must survive.
                for path in plan.originals.iter().rev() {
                    if let Err(e) = fs::remove_file(path) {
                        report(
                            98,
                            format!("WARNING: Could not remove {}: {e}", path.display()),
                        );
                    }
                }
                for dir in plan.folders.iter().rev() {
                    if let Err(e) = fs::remove_dir(dir) {
                        report(98, format!("WARNING: Kept {}: {e}", dir.display()));
                    }
                }
            } else {
                report(98, "Output is not smaller. Keeping originals.".into());
            }
        }
        if ctx.delete_temp {
            report(99, "Cleaning up working files...".into());
            work.cleanup = false;
            if let Err(e) = fs::remove_dir_all(&work.path) {
                report(
                    99,
                    format!("WARNING: Could not remove {}: {e}", work.path.display()),
                );
            }
        } else {
            report(99, format!("Working files kept in {}", work.path.display()));
        }

        let elapsed = start_time.elapsed();
        let elapsed_secs = elapsed.as_secs();
        let elapsed_str = if elapsed_secs >= 60 {
            format!("{}m {:02}s", elapsed_secs / 60, elapsed_secs % 60)
        } else {
            format!("{}.{}s", elapsed_secs, elapsed.subsec_millis() / 100)
        };
        report(
            100,
            format!("Process completed! Total time: {}", elapsed_str),
        );
        Ok(PhaseTimings {
            extract_secs: convert_start.duration_since(extract_start).as_secs_f64(),
            convert_secs: archive_start.duration_since(convert_start).as_secs_f64(),
            archive_secs,
        })
    }

    pub(crate) fn archive_pages(root: &Path) -> Result<Vec<(PathBuf, PathBuf)>, String> {
        let mut plan = Plan::default();
        plan.collect(root, Path::new(""), None)?;
        let base = root.file_name().ok_or("Archive has no name")?;
        for (_, dest) in &mut plan.pages {
            *dest = dest
                .strip_prefix(base)
                .map_err(|e| e.to_string())?
                .to_owned();
        }
        Ok(plan.pages)
    }

    pub(crate) fn extract_archive(
        file: &Path,
        dest_folder: &Path,
        fallback_7z: &str,
    ) -> Result<(), String> {
        let use_7z = !fallback_7z.trim().is_empty() && Path::new(fallback_7z).is_file();
        fs::create_dir_all(dest_folder)
            .map_err(|e| format!("Failed to create {}: {}", dest_folder.display(), e))?;

        if use_7z {
            let mut cmd = Command::new(fallback_7z);
            cmd.arg("x")
                .arg(file)
                .arg(format!("-o{}", dest_folder.display()))
                .arg("-y")
                .arg("-aou");
            // Run 7z in the background without spawning a visible console window.
            #[cfg(windows)]
            cmd.creation_flags(CREATE_NO_WINDOW);
            let output = cmd
                .output()
                .map_err(|e| format!("7z extraction failed: {}", e))?;
            if !output.status.success() {
                return Err(format!(
                    "7z failed for {} (exit {:?}): {}",
                    file.display(),
                    output.status.code(),
                    String::from_utf8_lossy(&output.stderr).trim()
                ));
            }
        } else {
            let ext = file
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("")
                .to_lowercase();
            if ext == "zip" || ext == "cbz" {
                let f = fs::File::open(file).map_err(|e| e.to_string())?;
                let mut archive = ZipArchive::new(f).map_err(|e| e.to_string())?;
                archive.extract(dest_folder).map_err(|e| e.to_string())?;
            } else {
                return Err(format!(
                    "Cannot extract {} without 7z.exe configured.",
                    file.display()
                ));
            }
        }
        Ok(())
    }

    fn convert_images<F>(
        ctx: &ProcessorContext,
        tasks: &[(PathBuf, PathBuf)],
        report: &F,
    ) -> Result<usize, String>
    where
        F: Fn(usize, String) + Sync + Send,
    {
        let total = tasks.len();
        let completed = AtomicUsize::new(0);
        let failed = AtomicUsize::new(0);
        let passthrough = AtomicUsize::new(0);
        let engine = ImageEngine {
            trim_pages: ctx.trim_pages,
            smart_trim_pages: ctx.smart_trim_pages,
            trim_min_size: ctx.trim_min_size,
            smart_trim_threshold: ctx.smart_trim_threshold,
            smart_trim_tolerance: ctx.smart_trim_tolerance,
            resize_percentage: Self::parse_resize_percentage(&ctx.resize),
            quality: ctx.quality,
            fast: ctx.fast,
        };
        let reencode =
            engine.trim_pages || engine.smart_trim_pages || engine.resize_percentage.is_some();
        tasks
            .par_iter()
            .try_for_each(|(source, dest)| -> Result<(), String> {
                let ext = source.extension().ok_or("Missing page extension")?;
                if !reencode && ext.eq_ignore_ascii_case("webp") {
                    fs::copy(source, dest)
                        .map_err(|e| format!("Copying {}: {e}", source.display()))?;
                    passthrough.fetch_add(1, Ordering::Relaxed);
                } else if let Err(e) = engine.process_image(source, dest) {
                    let fallback = dest.with_extension(ext);
                    if fallback != *dest && dest.exists() {
                        fs::remove_file(dest).map_err(|e| e.to_string())?;
                    }
                    fs::copy(source, &fallback)
                        .map_err(|err| format!("{}: {e}. Copy failed: {err}", source.display()))?;
                    failed.fetch_add(1, Ordering::Relaxed);
                    report(
                        25,
                        format!("WARNING: Copied original {}: {e}", source.display()),
                    );
                }
                let c = completed.fetch_add(1, Ordering::Relaxed) + 1;
                if c.is_multiple_of(5) || c == total {
                    report(
                        25 + c * 55 / total,
                        format!("Converted {c} of {total} files"),
                    );
                }
                Ok(())
            })?;
        let copied = passthrough.load(Ordering::Relaxed);
        if copied > 0 {
            report(
                80,
                format!("{copied} WebP pages copied without re-encoding"),
            );
        }
        Ok(failed.load(Ordering::Relaxed))
    }

    pub(crate) fn parse_resize_percentage(s: &str) -> Option<f32> {
        s.trim()
            .trim_end_matches('%')
            .trim()
            .parse::<f32>()
            .ok()
            .filter(|pct| *pct > 0.0 && (pct - 100.0).abs() > f32::EPSILON)
    }

    fn archive_results(
        ctx: &ProcessorContext,
        temp_path: &Path,
        dest_dir: &str,
    ) -> Result<u64, String> {
        let mut total_size = 0;
        let mut items = fs::read_dir(temp_path)
            .map_err(|e| e.to_string())?
            .map(|entry| entry.map(|e| e.path()))
            .collect::<io::Result<Vec<_>>>()
            .map_err(|e| e.to_string())?;
        items.sort();
        if items.is_empty() {
            return Err("No pages to archive".into());
        }

        if ctx.zip_mode == "single" {
            let names: Vec<String> = items
                .iter()
                .filter_map(|p| p.file_name())
                .map(|f| f.to_string_lossy().to_string())
                .collect();
            let base_name = Self::get_smart_base_name(&names, ctx.include_range_in_name);
            let zip_path = Self::get_unique_file_path(dest_dir, &format!("{}.cbz", base_name));
            Self::zip_dir(temp_path, &zip_path)?;
            total_size += fs::metadata(&zip_path).map_err(|e| e.to_string())?.len();
        } else if ctx.zip_mode == "individual" {
            for item in items {
                if item.is_dir() {
                    let name = match item.file_name() {
                        Some(n) => n.to_string_lossy().to_string(),
                        None => continue, // skip drive roots
                    };
                    let zip_path = Self::get_unique_file_path(dest_dir, &format!("{}.cbz", name));
                    Self::zip_dir(&item, &zip_path)?;
                    total_size += fs::metadata(&zip_path).map_err(|e| e.to_string())?.len();
                } else if item.is_file() {
                    let root_name = item.file_stem().unwrap_or_default().to_string_lossy();
                    let zip_path =
                        Self::get_unique_file_path(dest_dir, &format!("{}.cbz", root_name));
                    Self::zip_single_file(&item, &zip_path)?;
                    total_size += fs::metadata(&zip_path).map_err(|e| e.to_string())?.len();
                }
            }
        } else {
            // mode = none
            let names: Vec<String> = items
                .iter()
                .filter_map(|p| p.file_name())
                .map(|f| f.to_string_lossy().to_string())
                .collect();
            let base_name = Self::get_smart_base_name(&names, ctx.include_range_in_name);
            let target_path = Self::get_unique_folder_path(dest_dir, &base_name);
            total_size += Self::copy_dir(temp_path, Path::new(&target_path))?;
        }

        Ok(total_size)
    }

    fn zip_dir(path: &Path, dest: &str) -> Result<(), String> {
        let file = fs::File::create_new(dest).map_err(|e| format!("Zip Error: {}", e))?;
        let mut zip = ZipWriter::new(io::BufWriter::with_capacity(256 * 1024, file));
        let options =
            SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);

        let walker = walkdir::WalkDir::new(path).sort_by_file_name();
        for entry in walker {
            let entry = entry.map_err(|e| e.to_string())?;
            let p = entry.path();
            let name = p
                .strip_prefix(path)
                .map_err(|e| e.to_string())?
                .to_string_lossy()
                .replace("\\", "/");
            if name.is_empty() {
                continue;
            }

            if entry.file_type().is_file() {
                zip.start_file(name, options).map_err(|e| e.to_string())?;
                let mut f = fs::File::open(p).map_err(|e| e.to_string())?;
                io::copy(&mut f, &mut zip).map_err(|e| e.to_string())?;
            } else if entry.file_type().is_dir() {
                zip.add_directory(name, options)
                    .map_err(|e| e.to_string())?;
            }
        }
        zip.finish()
            .map_err(|e| e.to_string())?
            .flush()
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    fn zip_single_file(src: &Path, dest: &str) -> Result<(), String> {
        let file = fs::File::create_new(dest).map_err(|e| e.to_string())?;
        let mut zip = ZipWriter::new(io::BufWriter::with_capacity(256 * 1024, file));
        let options =
            SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
        let name = src.file_name().unwrap().to_string_lossy().to_string();
        zip.start_file(name, options).map_err(|e| e.to_string())?;
        let mut f = fs::File::open(src).map_err(|e| e.to_string())?;
        io::copy(&mut f, &mut zip).map_err(|e| e.to_string())?;
        zip.finish()
            .map_err(|e| e.to_string())?
            .flush()
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    fn copy_dir(src: &Path, dest: &Path) -> Result<u64, String> {
        let mut size = 0;
        fs::create_dir(dest).map_err(|e| e.to_string())?;
        let walker = walkdir::WalkDir::new(src);
        for entry in walker {
            let entry = entry.map_err(|e| e.to_string())?;
            if entry.file_type().is_file() {
                let rel = entry.path().strip_prefix(src).map_err(|e| e.to_string())?;
                let tgt = dest.join(rel);
                if let Some(parent) = tgt.parent() {
                    fs::create_dir_all(parent).map_err(|e| e.to_string())?;
                }
                size += fs::copy(entry.path(), &tgt)
                    .map_err(|e| format!("Copy {} failed: {}", tgt.display(), e))?;
            }
        }
        Ok(size)
    }

    fn get_unique_folder_path(dest_dir: &str, folder_name: &str) -> String {
        let mut full = Path::new(dest_dir).join(folder_name);
        let mut i = 1;
        while full.exists() {
            full = Path::new(dest_dir).join(format!("{}_{:03}", folder_name, i));
            i += 1;
        }
        full.to_string_lossy().to_string()
    }

    fn get_unique_file_path(dest_dir: &str, file_name: &str) -> String {
        let mut full = Path::new(dest_dir).join(file_name);
        let ext = full
            .extension()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        let name = full.file_stem().unwrap().to_string_lossy().into_owned();
        let ext_str = if ext.is_empty() {
            String::new()
        } else {
            format!(".{}", ext)
        };
        let mut i = 1;
        while full.exists() {
            full = Path::new(dest_dir).join(format!("{}_{:03}{}", name, i, ext_str));
            i += 1;
        }
        full.to_string_lossy().to_string()
    }

    fn get_smart_base_name(items: &[String], include_range: bool) -> String {
        let mut list = items.to_vec();
        list.sort();
        if list.is_empty() {
            return "archive".to_string();
        }

        let pattern = Regex::new(
            r"(?i)^(.*?)(?:[\s\-_.\(\[\]]*(?:v(?:ol)?\.?\s*\d+|ch(?:ap)?\.?\s*\d+|\(?\d{4}\)?))",
        )
        .unwrap();

        if list.len() == 1 {
            if let Some(caps) = pattern.captures(&list[0]) {
                let matched = caps
                    .get(1)
                    .unwrap()
                    .as_str()
                    .trim_matches(&[' ', '-', '_', '.', '('] as &[_]);
                if !matched.is_empty() {
                    return matched.to_string();
                }
            }
            return Path::new(&list[0])
                .file_stem()
                .unwrap()
                .to_string_lossy()
                .to_string();
        }

        let first = &list[0];
        let last = &list[list.len() - 1];

        if let (Some(cap_f), Some(cap_l)) = (pattern.captures(first), pattern.captures(last)) {
            let pref_f = cap_f
                .get(1)
                .unwrap()
                .as_str()
                .trim_matches(&[' ', '-', '_', '.', '('] as &[_]);
            let pref_l = cap_l
                .get(1)
                .unwrap()
                .as_str()
                .trim_matches(&[' ', '-', '_', '.', '('] as &[_]);

            if !pref_f.is_empty() && pref_f.eq_ignore_ascii_case(pref_l) {
                if !include_range {
                    return pref_f.to_string();
                }

                // Get ranges (quick extract volume/number part)
                // Slice at the capture end: pref_* may have had leading chars trimmed.
                let marker_f = first[cap_f.get(1).unwrap().end()..]
                    .trim_matches(&[' ', '-', '_', '.', '(', ')'] as &[_]);
                let marker_l = last[cap_l.get(1).unwrap().end()..]
                    .trim_matches(&[' ', '-', '_', '.', '(', ')'] as &[_]);

                if !marker_f.is_empty() && !marker_l.is_empty() && marker_f != marker_l {
                    return format!("{} {}-{}", pref_f, marker_f, marker_l);
                }
                return pref_f.to_string();
            }
        }

        if let Some(caps) = pattern.captures(first) {
            let pref = caps
                .get(1)
                .unwrap()
                .as_str()
                .trim_matches(&[' ', '-', '_', '.', '('] as &[_]);
            if !pref.is_empty() {
                return pref.to_string();
            }
        }
        Path::new(first)
            .file_stem()
            .unwrap()
            .to_string_lossy()
            .to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_context(root: &Path) -> ProcessorContext {
        let input = root.join("book");
        fs::create_dir(&input).unwrap();
        ProcessorContext {
            source_items: vec![input.to_string_lossy().into_owned()],
            temp_folder: root.join("temp").to_string_lossy().into_owned(),
            final_folder: root.join("out").to_string_lossy().into_owned(),
            fallback_7z: String::new(),
            threads: 2,
            resize: "100%".into(),
            quality: 67.,
            fast: false,
            delete_source: false,
            copy_final: true,
            trim_pages: true,
            smart_trim_pages: true,
            trim_min_size: 0.75,
            smart_trim_threshold: 0.97,
            smart_trim_tolerance: 8.,
            zip_mode: "individual".into(),
            delete_temp: true,
            include_range_in_name: true,
        }
    }

    fn run(ctx: &ProcessorContext) -> Result<PhaseTimings, String> {
        ComicProcessor::process(ctx, std::sync::mpsc::channel().0)
    }

    fn page(path: &Path) {
        image::RgbImage::from_pixel(100, 100, image::Rgb([53, 103, 71]))
            .save(path)
            .unwrap();
    }

    #[test]
    fn unrelated_temp_files_survive_and_collisions_preserve_both_pages() {
        let dir = Workspace::create(&std::env::temp_dir()).unwrap();
        let ctx = test_context(&dir.path);
        let marker = dir.path.join("temp/keep.txt");
        fs::create_dir(&ctx.temp_folder).unwrap();
        fs::write(&marker, b"existing").unwrap();
        page(&dir.path.join("book/01.png"));
        page(&dir.path.join("book/01.jpg"));
        run(&ctx).unwrap();
        assert_eq!(fs::read(marker).unwrap(), b"existing");
        assert_eq!(fs::read_dir(&ctx.temp_folder).unwrap().count(), 1);
        let mut zip =
            ZipArchive::new(fs::File::open(dir.path.join("out/book.cbz")).unwrap()).unwrap();
        assert_eq!(zip.len(), 2);
        for name in ["01.webp", "01_001.webp"] {
            let mut bytes = Vec::new();
            io::copy(&mut zip.by_name(name).unwrap(), &mut bytes).unwrap();
            assert_eq!(image::load_from_memory(&bytes).unwrap().width(), 100);
        }
    }

    #[test]
    fn equal_folder_names_and_archive_inside_folder_are_independent() {
        let dir = Workspace::create(&std::env::temp_dir()).unwrap();
        let mut ctx = test_context(&dir.path);
        let second = dir.path.join("other/book");
        fs::create_dir_all(&second).unwrap();
        ctx.source_items.push(second.to_string_lossy().into_owned());
        page(&dir.path.join("book/01.bmp"));
        page(&second.join("01.png"));
        ComicProcessor::zip_single_file(
            &second.join("01.png"),
            dir.path.join("book/book.cbz").to_str().unwrap(),
        )
        .unwrap();
        run(&ctx).unwrap();
        let outputs = fs::read_dir(&ctx.final_folder).unwrap();
        assert_eq!(outputs.count(), 3);
        for name in ["book.cbz", "book_001.cbz", "book_002.cbz"] {
            let zip =
                ZipArchive::new(fs::File::open(dir.path.join("out").join(name)).unwrap()).unwrap();
            assert_eq!(zip.len(), 1);
        }
    }

    #[test]
    fn fallback_copy_prevents_deletion_even_if_smaller() {
        let dir = Workspace::create(&std::env::temp_dir()).unwrap();
        let mut ctx = test_context(&dir.path);
        ctx.delete_source = true;
        page(&dir.path.join("book/ok.bmp"));
        fs::write(dir.path.join("book/bad.jpg"), b"invalid").unwrap();
        run(&ctx).unwrap();
        assert!(dir.path.join("book/ok.bmp").exists());
        assert!(dir.path.join("book/bad.jpg").exists());
        let mut zip =
            ZipArchive::new(fs::File::open(dir.path.join("out/book.cbz")).unwrap()).unwrap();
        assert!(zip.by_name("bad.jpg").is_ok());
    }

    #[test]
    fn empty_or_overlapping_sources_fail_safely() {
        let dir = Workspace::create(&std::env::temp_dir()).unwrap();
        let mut ctx = test_context(&dir.path);
        ctx.delete_source = true;
        assert!(run(&ctx).is_err());
        assert!(dir.path.join("book").is_dir());
        page(&dir.path.join("book/page.bmp"));
        ctx.temp_folder = dir.path.join("book/tmp").to_string_lossy().into_owned();
        assert!(run(&ctx).is_err());
        ctx.temp_folder = dir.path.join("temp").to_string_lossy().into_owned();
        ctx.final_folder = dir.path.join("book/out").to_string_lossy().into_owned();
        assert!(run(&ctx).is_err());
        assert!(dir.path.join("book/page.bmp").exists());
    }

    #[test]
    fn no_copy_needs_no_final_path_and_does_not_remove_unrelated_sources() {
        let dir = Workspace::create(&std::env::temp_dir()).unwrap();
        let mut ctx = test_context(&dir.path);
        ctx.copy_final = false;
        ctx.final_folder.clear();
        ctx.delete_source = true;
        ctx.zip_mode = "none".into();
        page(&dir.path.join("book/01.bmp"));
        fs::write(dir.path.join("book/notes.txt"), b"keep").unwrap();
        run(&ctx).unwrap();
        assert!(dir.path.join("book_001/book/01.webp").exists());
        assert!(dir.path.join("book/notes.txt").exists());
        assert!(dir.path.join("book/01.bmp").exists());
    }

    #[test]
    fn successful_smaller_output_allows_explicit_cleanup() {
        let dir = Workspace::create(&std::env::temp_dir()).unwrap();
        let mut ctx = test_context(&dir.path);
        ctx.delete_source = true;
        ctx.zip_mode = "single".into();
        page(&dir.path.join("book/01.bmp"));
        run(&ctx).unwrap();
        assert!(!dir.path.join("book").exists());
        assert!(dir.path.join("out/book.cbz").exists());
    }

    #[test]
    fn benchmark_matches_nested_and_duplicate_page_names() {
        let dir = Workspace::create(&std::env::temp_dir()).unwrap();
        fs::create_dir(dir.path.join("chapter")).unwrap();
        page(&dir.path.join("chapter/1.jpg"));
        page(&dir.path.join("chapter/1.png"));
        page(&dir.path.join("1.png"));
        let names: HashSet<_> = ComicProcessor::archive_pages(&dir.path)
            .unwrap()
            .into_iter()
            .map(|(_, target)| target)
            .collect();
        assert_eq!(
            names,
            HashSet::from([
                PathBuf::from("1.webp"),
                PathBuf::from("chapter/1.webp"),
                PathBuf::from("chapter/1_001.webp")
            ])
        );
    }

    fn names(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn base_name_single_volume() {
        assert_eq!(
            ComicProcessor::get_smart_base_name(&names(&["YuYu Hakusho v01"]), false),
            "YuYu Hakusho"
        );
        assert_eq!(
            ComicProcessor::get_smart_base_name(&names(&["YuYu Hakusho v01"]), true),
            "YuYu Hakusho"
        );
    }

    #[test]
    fn base_name_volume_range() {
        assert_eq!(
            ComicProcessor::get_smart_base_name(
                &names(&["YuYu Hakusho v06", "YuYu Hakusho v01"]),
                true
            ),
            "YuYu Hakusho v01-v06"
        );
    }

    #[test]
    fn base_name_range_excluded() {
        assert_eq!(
            ComicProcessor::get_smart_base_name(
                &names(&["YuYu Hakusho v01", "YuYu Hakusho v06"]),
                false
            ),
            "YuYu Hakusho"
        );
    }

    #[test]
    fn base_name_range_with_leading_trimmed_chars() {
        assert_eq!(
            ComicProcessor::get_smart_base_name(&names(&[" Ñoño v01", " Ñoño v03"]), true),
            "Ñoño v01-v03"
        );
    }

    #[test]
    fn base_name_empty_list() {
        assert_eq!(ComicProcessor::get_smart_base_name(&[], true), "archive");
        assert_eq!(ComicProcessor::get_smart_base_name(&[], false), "archive");
    }

    #[test]
    fn base_name_no_pattern_fallback() {
        assert_eq!(
            ComicProcessor::get_smart_base_name(&names(&["JustAName", "OtherName"]), true),
            "JustAName"
        );
    }

    #[test]
    fn unique_file_path_suffixes_existing() {
        let dir = std::env::temp_dir().join(format!("cc_test_uniqf_{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("book.cbz"), b"x").unwrap();
        let got = ComicProcessor::get_unique_file_path(dir.to_str().unwrap(), "book.cbz");
        assert!(got.ends_with("book_001.cbz"), "got: {}", got);
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn unique_file_path_free_name_unchanged() {
        let dir = std::env::temp_dir().join(format!("cc_test_uniqf2_{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let got = ComicProcessor::get_unique_file_path(dir.to_str().unwrap(), "free.cbz");
        assert!(got.ends_with("free.cbz"), "got: {}", got);
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn unique_folder_path_suffixes_existing() {
        let dir = std::env::temp_dir().join(format!("cc_test_uniqd_{}", std::process::id()));
        fs::create_dir_all(dir.join("out")).unwrap();
        let got = ComicProcessor::get_unique_folder_path(dir.to_str().unwrap(), "out");
        assert!(got.ends_with("out_001"), "got: {}", got);
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn resize_parsing() {
        assert_eq!(ComicProcessor::parse_resize_percentage("50%"), Some(50.0));
        assert_eq!(ComicProcessor::parse_resize_percentage("50"), Some(50.0));
        assert_eq!(
            ComicProcessor::parse_resize_percentage(" 75 % "),
            Some(75.0)
        );
        assert_eq!(ComicProcessor::parse_resize_percentage("abc"), None);
        assert_eq!(ComicProcessor::parse_resize_percentage("0"), None);
        assert_eq!(ComicProcessor::parse_resize_percentage("-10"), None);
        assert_eq!(ComicProcessor::parse_resize_percentage("100"), None);
        assert_eq!(ComicProcessor::parse_resize_percentage("100%"), None);
        assert_eq!(ComicProcessor::parse_resize_percentage(""), None);
    }
}
