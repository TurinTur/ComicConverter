# Comic Converter (Rust)

A fast, cross-platform desktop application for batch-converting comic archives
(CBZ, ZIP, CBR, RAR, 7z or plain folders of images) into size-optimized CBZ
files with WebP-encoded pages.

The active Rust crate is at the repository root. The original C# / WPF
application is in [ComicConverter-dotnet.zip](./Archive/ComicConverter-dotnet.zip).
Extract it into a separate directory to inspect the .NET project.

## Build and run

Install [Rust](https://rustup.rs) and a native linker. On Windows, use
the MSVC Build Tools or MinGW with the GNU Rust toolchain.

```sh
cargo build --release --locked
cargo test --locked
```

For Windows with MSYS2 MinGW installed in the default location, use PowerShell.

```powershell
$env:Path = "C:\msys64\mingw64\bin;" + $env:Path
cargo +stable-x86_64-pc-windows-gnu build --release --locked
.\target\release\comic_converter.exe
```

The Windows release executable opens without a console. It saves the queue
and preferences in `settings.json` beside the executable.

The application icon is embedded automatically during compilation. Its
multi-resolution Windows ICO and matching window PNG are in `assets/`.

## Convert comics

1. Drag files or folders onto the window, or use **Add files** and **Add folder**.
   Hover over a name to see its full path. The × button removes it from the queue.
2. Select **Output** and **Working** locations outside the source folders.
   If **Use output folder** is off, the app writes next to the working folder.
   Set **7-Zip** to the path of `7z.exe` for CBR, RAR or 7z inputs.
   When configured, 7-Zip also handles CBZ and ZIP. Otherwise those formats
   use the built-in ZIP reader.
3. Choose one combined CBZ, one CBZ per source, or folders of converted pages.
   A source folder can contain both loose pages and archives. In individual
   mode each archive has its own CBZ.
4. Select **Start conversion**. Follow progress under **Activity** or use
   **Copy log** to copy the last 4,096 lines.

### Image settings

- **Quality** ranges from 0 to 100 and defaults to 67. **Fast encoding**
  uses libwebp method 2. It reduces encoding time at the cost of potentially
  larger files and slight differences in detail. It is off by default.
- **Trim uniform borders** removes solid margins. **Smart trim** tolerates
  small marks such as page numbers. Both passes respect the minimum retained
  width and height relative to the original page (75% by default).
  The default smart threshold is 97% with 8% color tolerance.
- **Resize** applies a Lanczos3 filter after cropping. Both `75` and `75%`
  are accepted. With 100% and both trim options off, existing WebP pages
  are copied directly, regardless of the quality setting.
- **Worker threads** defaults to the logical CPU count. Lower it if several
  high-resolution pages processing at once use too much memory.

### Originals and working files

Each run creates a private subdirectory under **Working**. Cleanup only
removes that run's subdirectory. Existing output names receive a numeric suffix.
If a page cannot be converted, the app tries to keep the original page in the
output and logs a warning.

**Delete originals if smaller** is optional and permanent. It compares total
batch sizes and only runs after a successful, strictly smaller result. Errors,
fallback copies and unsupported files prevent source deletion. Output includes
supported page images (JPEG, PNG, GIF, BMP, WebP). Keep originals if you need
additional files such as ComicInfo.xml.

## Benchmark mode

The CLI processes each source archive separately and removes its test outputs.
It reports extraction, conversion and writing times. Validation and cleanup are
outside these timings. Validation checks page counts, reads the output entries
and compares up to eight WebP pages per archive with their cropped and resized
source images. A sampled PSNR below 32 dB triggers a warning and below 28 dB
fails the run.

For a Windows release build, run from Command Prompt with redirected output
to capture the report.

```cmd
target\release\comic_converter.exe --benchmark "book.cbz" "book.cbr" --7z "C:\Program Files\7-Zip\7z.exe" --smart-trim --quality 67 --threads 12 > report.txt 2>&1
```

Add `--fast` to evaluate fast encoding. Use `--benchmark` without any
sources to print all options.

### Example measurements on Windows

Two runs per configuration used the same two CBZ files and one CBR file
(804 pages, 1,100.2 MiB), 7-Zip, 12 threads, quality 67, 100% scale and both
trim options. Times cover the three archives processed sequentially.
The second run used the final executable with direct phase timing. Earlier
measurements used progress messages to estimate the phase boundaries.

| Configuration | First run | Second run | Output |
|---|---:|---:|---:|
| Previous release build | 51.1 s | 49.7 s | 520.9 MiB |
| Updated, standard encoding | 49.2 s | 44.1 s | 520.9 MiB |
| Updated, fast encoding | 29.9 s | 28.0 s | 534.5 MiB |

All page counts matched. The updated benchmark compared 24 samples per run,
including cropped pages. The lowest PSNR was 31.5 dB in standard mode and
31.4 dB in fast mode. Both triggered a warning on the same book. The previous
benchmark skipped cropped samples, so its quality statistics are not comparable.

## Code map

| Module | Responsibility |
|---|---|
| `src/main.rs` | egui interface, worker thread, progress messages |
| `src/processor.rs` | File planning, parallel extraction and conversion, output and cleanup |
| `src/image_engine.rs` | Border detection on image views, resize, WebP encoding |
| `src/benchmark.rs` | CLI, phase timings and sample validation |
| `src/settings.rs` | JSON preferences with defaults for missing fields |

### Dependencies

| Crate      | Purpose                                  |
|------------|------------------------------------------|
| eframe/egui| GUI framework                            |
| rfd        | native file/folder dialogs               |
| image      | decoding, cropping, resizing             |
| webp       | WebP encoding                            |
| zip        | ZIP/CBZ read & write                     |
| walkdir    | recursive directory traversal            |
| rayon      | data parallelism                         |
| regex      | volume/chapter range parsing             |
| serde(+json)| settings persistence                    |
| chrono     | log timestamps                           |
| num_cpus   | default thread count                     |
