//! Headless benchmark + validation harness.
//!
//! Run with: `comic_converter.exe --benchmark <source...> --temp <dir> --final <dir> [options]`
//!
//! For each source archive it:
//!   1. Times extraction, conversion and archiving separately.
//!   2. Reports initial vs final size (bytes, % change).
//!   3. Validates page-count integrity (source pages == output CBZ entries).
//!   4. Validates trim correctness (output dimensions must match the expected crop).
//!   5. Measures perceived quality via PSNR between original and converted pages.
//!
//! Exit code is non-zero if any validation fails, so it can be used in CI.

use crate::image_engine::ImageEngine;
use crate::processor::{ComicProcessor, PhaseTimings, ProcessorContext, Workspace};
use image::ImageDecoder;
use std::env;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::mpsc;

use zip::ZipArchive;

pub struct BenchmarkConfig {
    pub sources: Vec<String>,
    pub temp_folder: String,
    pub final_folder: String,
    pub fallback_7z: String,
    pub threads: usize,
    pub resize: String,
    pub quality: f32,
    pub fast: bool,
    pub trim_pages: bool,
    pub smart_trim_pages: bool,
    pub trim_min_size: f64,
    pub smart_trim_threshold: f64,
    pub smart_trim_tolerance: f64,
}

#[derive(Default)]
pub struct BenchResult {
    pub name: String,
    pub initial_bytes: u64,
    pub final_bytes: u64,
    pub timings: Option<PhaseTimings>,
    pub pages_source: usize,
    pub pages_output: usize,
    /// PSNR samples (dB) between original and converted pages.
    pub psnr_samples: Vec<f64>,
    pub errors: Vec<String>,
    pub warnings: Vec<String>,
}

impl BenchResult {
    pub fn passed(&self) -> bool {
        self.errors.is_empty()
    }

    pub fn summary(&self) -> String {
        let mut lines = Vec::new();
        let status = if self.passed() { "PASS" } else { "FAIL" };
        lines.push(format!("=== {} : {} ===", self.name, status));

        let init_mb = self.initial_bytes as f64 / (1024.0 * 1024.0);
        let final_mb = self.final_bytes as f64 / (1024.0 * 1024.0);
        let delta = if self.initial_bytes > 0 {
            ((self.final_bytes as f64 - self.initial_bytes as f64) / self.initial_bytes as f64)
                * 100.0
        } else {
            0.0
        };
        lines.push(format!(
            "Size: {:.1} MiB -> {:.1} MiB ({:+.1}%)",
            init_mb, final_mb, delta
        ));

        if let Some(t) = &self.timings {
            let total = t.extract_secs + t.convert_secs + t.archive_secs;
            lines.push(format!(
                "Time: extract {:.1}s | convert {:.1}s | archive {:.1}s | total {:.1}s",
                t.extract_secs, t.convert_secs, t.archive_secs, total
            ));
            if self.pages_source > 0 && t.convert_secs > 0.0 {
                lines.push(format!(
                    "Throughput: {:.1} pages/s",
                    self.pages_source as f64 / t.convert_secs
                ));
            }
        }

        lines.push(format!(
            "Pages: {} source -> {} output{}",
            self.pages_source,
            self.pages_output,
            if self.pages_source != self.pages_output {
                "  MISMATCH!"
            } else {
                ""
            }
        ));

        if !self.psnr_samples.is_empty() {
            let min = self
                .psnr_samples
                .iter()
                .cloned()
                .fold(f64::INFINITY, f64::min);
            let finite: Vec<_> = self
                .psnr_samples
                .iter()
                .copied()
                .filter(|v| v.is_finite())
                .collect();
            let avg = if finite.is_empty() {
                f64::INFINITY
            } else {
                finite.iter().sum::<f64>() / finite.len() as f64
            };
            lines.push(format!(
                "PSNR: avg {:.1} dB, min {:.1} dB over {} sampled page(s)",
                avg,
                min,
                self.psnr_samples.len()
            ));
        }

        for w in &self.warnings {
            lines.push(format!("WARN: {}", w));
        }
        for e in &self.errors {
            lines.push(format!("ERROR: {}", e));
        }
        lines.join("\n")
    }
}

/// PSNR between two RGBA buffers of identical dimensions.
/// Returns None if the images differ in size or are identical (infinite PSNR).
pub fn psnr_rgba(a: &[u8], b: &[u8]) -> Option<f64> {
    if a.len() != b.len() || a.is_empty() {
        return None;
    }
    // Only compare RGB channels; alpha is irrelevant for perceived quality.
    let mut sq_sum: f64 = 0.0;
    let mut n = 0usize;
    for (ca, cb) in a.chunks_exact(4).zip(b.chunks_exact(4)) {
        for c in 0..3 {
            let d = (ca[c] as i32) - (cb[c] as i32);
            sq_sum += (d * d) as f64;
        }
        n += 1;
    }
    if n == 0 {
        return None;
    }
    let mse = sq_sum / (n as f64 * 3.0);
    if mse == 0.0 {
        return None; // identical images
    }
    Some(10.0 * (255.0f64 * 255.0 / mse).log10())
}

pub struct BenchmarkRunner;

impl BenchmarkRunner {
    /// CLI entry point: parses args, runs the benchmark, prints results.
    pub fn run_cli(args: &[String]) {
        let mut sources = Vec::new();
        let mut temp_folder = env::temp_dir()
            .join("comic_converter_bench")
            .to_string_lossy()
            .to_string();
        let mut final_folder = env::temp_dir()
            .join("comic_converter_bench_out")
            .to_string_lossy()
            .to_string();
        let mut fallback_7z = String::new();
        let mut threads = num_cpus::get();
        let mut resize = "100%".to_string();
        let mut fast = false;
        let mut quality = 67.0f32;
        let mut trim_pages = true;
        let mut smart_trim_pages = false;
        let mut trim_min_size = 0.75;
        let mut smart_trim_threshold = 0.97;
        let mut smart_trim_tolerance = 8.0;

        // Start at 1: args[0] is the executable path, not a source.
        let mut i = 1;
        while i < args.len() {
            match args[i].as_str() {
                "--temp" | "--final" | "--7z" | "--threads" | "--resize" | "--quality"
                | "--trim-min" | "--trim-threshold" | "--trim-tolerance" => {
                    let key = args[i].as_str();
                    i += 1;
                    if i >= args.len() {
                        eprintln!("Missing value for {}", key);
                        std::process::exit(2);
                    }
                    match key {
                        "--temp" => temp_folder = args[i].clone(),
                        "--final" => final_folder = args[i].clone(),
                        "--7z" => fallback_7z = args[i].clone(),
                        "--threads" => threads = args[i].parse().unwrap_or(threads),
                        "--resize" => resize = args[i].clone(),
                        "--quality" => quality = args[i].parse().unwrap_or(quality),
                        "--trim-min" => {
                            trim_min_size = args[i].parse::<f64>().unwrap_or(75.0) / 100.0
                        }
                        "--trim-threshold" => {
                            smart_trim_threshold = args[i].parse::<f64>().unwrap_or(97.0) / 100.0
                        }
                        "--trim-tolerance" => smart_trim_tolerance = args[i].parse().unwrap_or(8.0),
                        _ => {}
                    }
                }
                "--fast" => fast = true,
                "--no-trim" => trim_pages = false,
                "--smart-trim" => smart_trim_pages = true,
                // Marker flag only; sources are collected as positional args.
                "--benchmark" => {}
                s => sources.push(s.to_string()),
            }
            i += 1;
        }

        if sources.is_empty() {
            println!("Usage: comic_converter.exe --benchmark <sources...> [options]");
            println!();
            println!("Options:");
            println!("  --temp <dir>          Temp working folder (default: system temp)");
            println!("  --final <dir>         Output folder (default: system temp)");
            println!("  --7z <path>           Path to 7z.exe (needed for CBR/RAR)");
            println!("  --threads <n>         Worker threads (default: all cores)");
            println!("  --resize <pct>        Resize percentage, e.g. 75 or 75% (default: 100)");
            println!("  --quality <q>         WebP quality 0-100 (default: 67)");
            println!("  --fast                Faster WebP encoding (may produce larger files)");
            println!("  --no-trim             Disable standard trim");
            println!("  --smart-trim          Enable smart trim");
            println!("  --trim-min <pct>      Min kept size % (default: 75)");
            println!("  --trim-threshold <pct> Smart-trim bg threshold % (default: 97)");
            println!("  --trim-tolerance <n>  Smart-trim tolerance (default: 8)");
            std::process::exit(2);
        }

        let cfg = BenchmarkConfig {
            sources,
            temp_folder,
            final_folder,
            fallback_7z,
            threads,
            resize,
            quality,
            fast,
            trim_pages,
            smart_trim_pages,
            trim_min_size,
            smart_trim_threshold,
            smart_trim_tolerance,
        };

        println!("Benchmarking {} source(s)...", cfg.sources.len());
        println!(
            "Settings: threads={} quality={} resize={} trim={} smart_trim={} fast={}",
            cfg.threads, cfg.quality, cfg.resize, cfg.trim_pages, cfg.smart_trim_pages, cfg.fast
        );
        println!();

        let results = Self::run(&cfg);
        let mut failed = 0;
        for r in &results {
            println!("{}", r.summary());
            println!();
            if !r.passed() {
                failed += 1;
            }
        }

        // Overall summary
        let total_init: u64 = results.iter().map(|r| r.initial_bytes).sum();
        let total_final: u64 = results.iter().map(|r| r.final_bytes).sum();
        let total_secs: f64 = results
            .iter()
            .filter_map(|r| r.timings.as_ref())
            .map(|t| t.extract_secs + t.convert_secs + t.archive_secs)
            .sum();
        let total_pages: usize = results.iter().map(|r| r.pages_source).sum();

        println!("================ OVERALL ================");
        println!(
            "Sources: {} | Pages: {} | Total time: {:.1}s",
            results.len(),
            total_pages,
            total_secs
        );
        if total_init > 0 {
            println!(
                "Size: {:.1} MiB -> {:.1} MiB ({:+.1}%)",
                total_init as f64 / (1024.0 * 1024.0),
                total_final as f64 / (1024.0 * 1024.0),
                ((total_final as f64 - total_init as f64) / total_init as f64) * 100.0
            );
        }
        if total_secs > 0.0 && total_pages > 0 {
            println!(
                "Overall throughput: {:.1} pages/s",
                total_pages as f64 / total_secs
            );
        }
        println!(
            "Result: {} passed, {} failed",
            results.len() - failed,
            failed
        );

        std::process::exit(if failed > 0 { 1 } else { 0 });
    }

    pub fn run(cfg: &BenchmarkConfig) -> Vec<BenchResult> {
        let mut results = Vec::new();

        for source in &cfg.sources {
            let p = Path::new(source);
            if !p.exists() {
                results.push(BenchResult {
                    name: source.clone(),
                    initial_bytes: 0,
                    final_bytes: 0,
                    timings: None,
                    pages_source: 0,
                    pages_output: 0,
                    psnr_samples: Vec::new(),
                    errors: vec![format!("Source not found: {}", source)],
                    warnings: Vec::new(),
                });
                continue;
            }

            let result = Self::bench_one(cfg, p);
            results.push(result);
        }
        results
    }

    fn bench_one(cfg: &BenchmarkConfig, source: &Path) -> BenchResult {
        let name = source
            .file_stem()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| source.to_string_lossy().to_string());

        let mut errors = Vec::new();
        let mut warnings = Vec::new();

        let initial_bytes = fs::metadata(source).map(|m| m.len()).unwrap_or(0);

        let create = || -> Result<_, String> {
            Ok((
                Workspace::create(Path::new(&cfg.temp_folder))?,
                Workspace::create(Path::new(&cfg.final_folder))?,
            ))
        };
        let (temp, output) = match create() {
            Ok(dirs) => dirs,
            Err(e) => {
                return BenchResult {
                    name,
                    initial_bytes,
                    errors: vec![e],
                    ..Default::default()
                };
            }
        };
        let temp_dir = temp.path.join("work");
        let final_dir = &output.path;
        let scratch = temp.path.join("originals");
        let src_page_files = match Self::extract_to(source, &scratch, &cfg.fallback_7z) {
            Ok(files) => files,
            Err(e) => {
                errors.push(format!("Failed to extract source for counting: {}", e));
                return BenchResult {
                    name,
                    initial_bytes,
                    errors,
                    ..Default::default()
                };
            }
        };

        let pages_source = src_page_files.len();
        if pages_source == 0 {
            errors.push("No pages found in source archive.".to_string());
            return BenchResult {
                name,
                initial_bytes,
                errors,
                ..Default::default()
            };
        }

        // Match relative paths so that two chapters can both have a page 001.
        let samples: Vec<_> = src_page_files
            .iter()
            .step_by((pages_source / 8).max(1))
            .take(8)
            .map(|(path, dest)| (dest, path))
            .collect();
        let engine = ImageEngine {
            trim_pages: cfg.trim_pages,
            smart_trim_pages: cfg.smart_trim_pages,
            trim_min_size: cfg.trim_min_size,
            smart_trim_threshold: cfg.smart_trim_threshold,
            smart_trim_tolerance: cfg.smart_trim_tolerance,
            resize_percentage: ComicProcessor::parse_resize_percentage(&cfg.resize),
            quality: cfg.quality,
            fast: cfg.fast,
        };

        // ---- Run the real pipeline with phase timing ----
        let timings = Self::run_pipeline(cfg, source, &temp_dir, final_dir, &mut errors);

        // ---- Locate the produced archive(s) ----
        let outputs: Vec<PathBuf> = fs::read_dir(final_dir)
            .map(|rd| {
                rd.flatten()
                    .map(|e| e.path())
                    .filter(|p| {
                        matches!(
                            p.extension()
                                .and_then(|e| e.to_str())
                                .map(|e| e.to_lowercase())
                                .as_deref(),
                            Some("cbz") | Some("zip")
                        )
                    })
                    .collect()
            })
            .unwrap_or_default();

        if outputs.is_empty() {
            errors.push("No output CBZ/ZIP was produced.".to_string());
        }

        let mut pages_output = 0usize;
        let mut psnr_samples = Vec::new();

        for out in &outputs {
            let result = Self::visit_pages(out, |entry, bytes| {
                pages_output += 1;
                if !entry
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("webp"))
                {
                    return Err(format!("Unconverted page: {}", entry.display()));
                }
                if let Some((_, source)) = samples.iter().find(|(path, _)| *path == entry) {
                    let img = image::open(source).map_err(|e| e.to_string())?;
                    let reference = engine.prepare(img)?.into_rgba8();
                    let page = Self::decode_webp(bytes)
                        .ok_or_else(|| format!("Invalid WebP: {}", entry.display()))?;
                    if reference.dimensions() != page.dimensions() {
                        return Err(format!("Unexpected page size: {}", entry.display()));
                    }
                    psnr_samples.push(
                        psnr_rgba(reference.as_raw(), page.as_raw()).unwrap_or(f64::INFINITY),
                    );
                }
                Ok(())
            });
            if let Err(e) = result {
                errors.push(e);
            }
        }
        if psnr_samples.len() != samples.len() {
            errors.push(format!(
                "Matched {} of {} sample pages",
                psnr_samples.len(),
                samples.len()
            ));
        }

        // Page integrity check
        if pages_output != pages_source && !outputs.is_empty() {
            errors.push(format!(
                "Page count mismatch: source has {}, output has {}",
                pages_source, pages_output
            ));
        }

        // Quality gate: q67 WebP should land well above these thresholds.
        let finite: Vec<f64> = psnr_samples
            .iter()
            .cloned()
            .filter(|p| p.is_finite())
            .collect();
        if !finite.is_empty() {
            let min = finite.iter().cloned().fold(f64::INFINITY, f64::min);
            if min < 28.0 {
                errors.push(format!(
                    "Perceived quality too low: min PSNR {:.1} dB (< 28)",
                    min
                ));
            } else if min < 32.0 {
                warnings.push(format!(
                    "Perceived quality borderline: min PSNR {:.1} dB (< 32)",
                    min
                ));
            }
        }

        // Measure output size BEFORE the run dirs are cleaned up.
        let final_bytes: u64 = outputs
            .iter()
            .filter_map(|p| fs::metadata(p).ok())
            .map(|m| m.len())
            .sum();

        BenchResult {
            name,
            initial_bytes,
            final_bytes,
            timings,
            pages_source,
            pages_output,
            psnr_samples,
            errors,
            warnings,
        }
    }

    fn run_pipeline(
        cfg: &BenchmarkConfig,
        source: &Path,
        temp_dir: &Path,
        final_dir: &Path,
        errors: &mut Vec<String>,
    ) -> Option<PhaseTimings> {
        let ctx = ProcessorContext {
            source_items: vec![source.to_string_lossy().to_string()],
            temp_folder: temp_dir.to_string_lossy().to_string(),
            final_folder: final_dir.to_string_lossy().to_string(),
            fallback_7z: cfg.fallback_7z.clone(),
            threads: cfg.threads,
            resize: cfg.resize.clone(),
            quality: cfg.quality,
            fast: cfg.fast,
            delete_source: false,
            copy_final: true,
            trim_pages: cfg.trim_pages,
            smart_trim_pages: cfg.smart_trim_pages,
            trim_min_size: cfg.trim_min_size,
            smart_trim_threshold: cfg.smart_trim_threshold,
            smart_trim_tolerance: cfg.smart_trim_tolerance,
            zip_mode: "individual".to_string(),
            delete_temp: false,
            include_range_in_name: true,
        };

        let (tx, rx) = mpsc::channel();
        drop(rx);
        match ComicProcessor::process(&ctx, tx) {
            Ok(timings) => Some(timings),
            Err(err) => {
                errors.push(err);
                None
            }
        }
    }

    fn extract_to(
        dir: &Path,
        dest: &Path,
        fallback_7z: &str,
    ) -> Result<Vec<(PathBuf, PathBuf)>, String> {
        ComicProcessor::extract_archive(dir, dest, fallback_7z)?;
        ComicProcessor::archive_pages(dest)
    }

    fn visit_pages(
        path: &Path,
        mut visit: impl FnMut(&Path, &[u8]) -> Result<(), String>,
    ) -> Result<(), String> {
        let f = fs::File::open(path).map_err(|e| e.to_string())?;
        let mut ar = ZipArchive::new(f).map_err(|e| e.to_string())?;
        let mut buf = Vec::new();
        for i in 0..ar.len() {
            let mut file = ar.by_index(i).map_err(|e| e.to_string())?;
            if file.is_dir() {
                continue;
            }
            let name = file.name().to_string();
            buf.clear();
            file.read_to_end(&mut buf).map_err(|e| e.to_string())?;
            visit(Path::new(&name), &buf)?;
        }
        Ok(())
    }

    fn decode_webp(bytes: &[u8]) -> Option<image::RgbaImage> {
        use image::ColorType;
        let decoder = image::codecs::webp::WebPDecoder::new(std::io::Cursor::new(bytes)).ok()?;
        let (w, h) = decoder.dimensions();
        let color_type = decoder.color_type();
        let mut raw = vec![0u8; usize::try_from(decoder.total_bytes()).ok()?];
        decoder.read_image(&mut raw).ok()?;
        // Opaque WebPs decode as Rgb8; normalize everything to RGBA so PSNR
        // comparisons against the original page are apples-to-apples.
        match color_type {
            ColorType::Rgba8 => image::RgbaImage::from_raw(w, h, raw),
            ColorType::Rgb8 => Some(
                image::DynamicImage::ImageRgb8(image::RgbImage::from_raw(w, h, raw)?).to_rgba8(),
            ),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{Rgba, RgbaImage};

    #[test]
    fn psnr_identical_returns_none() {
        let a = vec![128u8; 4 * 100];
        assert_eq!(psnr_rgba(&a, &a), None);
    }

    #[test]
    fn psnr_size_mismatch_or_empty_returns_none() {
        assert_eq!(psnr_rgba(&[0u8; 8], &[0u8; 16]), None);
        assert_eq!(psnr_rgba(&[], &[]), None);
    }

    #[test]
    fn psnr_known_difference() {
        let a = vec![100u8, 100, 100, 255];
        let b = vec![101u8, 101, 101, 255];
        let p = psnr_rgba(&a, &b).unwrap();
        let expected = 10.0 * (255.0f64 * 255.0 / 1.0).log10();
        assert!(
            (p - expected).abs() < 1e-9,
            "got {} expected {}",
            p,
            expected
        );
    }

    #[test]
    fn webp_encode_decode_roundtrip() {
        let img = RgbaImage::from_pixel(37, 23, Rgba([10, 200, 30, 255]));
        let mem = webp::Encoder::from_rgba(img.as_raw(), 37, 23).encode(67.0);
        let dec = BenchmarkRunner::decode_webp(&mem).expect("decode failed");
        assert_eq!(dec.dimensions(), (37, 23));
    }
}
