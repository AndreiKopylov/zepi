use std::{
    fs::{self, File},
    io::{self, BufWriter, Write},
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::{Context as _, Result, bail, ensure};
use cpal::{
    DeviceId, ErrorKind, FromSample, Sample, SampleFormat, SizedSample,
    traits::{DeviceTrait, StreamTrait},
};
use parking_lot::Mutex;
use rodio::{buffer::SamplesBuffer, nz};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::RodioExt as _;

const VERSION: &str = "1.9.2";
const CPU_ZIP: &str = "whisper-bin-x64.zip";
const CUDA_ZIPS: [&str; 2] = [
    "whisper-bin-win-cuda-11.8.0-x64.zip",
    "whisper-cublas-11.8.0-bin-x64.zip",
];
const RELEASES: &str = "https://github.com/ggml-org/whisper.cpp/releases";
const ACTIVE_VERSION: &str = "whisper-version";
const MODEL: &str = "ggml-large-v3-turbo-q5_0.bin";
const VAD: &str = "ggml-silero-v6.2.0.bin";
const CUBLAS: [&str; 2] = ["cublas64_11.dll", "cublasLt64_11.dll"];
const RATE: u32 = 16_000;
pub const MAX_SECONDS: u32 = 60;

#[derive(Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Backend {
    #[default]
    Cpu,
    Cuda,
}

impl Backend {
    fn folder(self, version: &str) -> String {
        let backend = match self {
            Self::Cpu => "cpu",
            Self::Cuda => "cuda",
        };
        format!("whisper-{version}-{backend}")
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Language {
    Auto,
    #[default]
    Ru,
    En,
}

impl Language {
    fn code(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Ru => "ru",
            Self::En => "en",
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub enabled: bool,
    pub backend: Backend,
    pub language: Language,
    pub install_dir: Option<PathBuf>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            enabled: true,
            backend: Backend::default(),
            language: Language::default(),
            install_dir: None,
        }
    }
}

impl Config {
    pub fn install_dir(&self, settings_dir: &Path) -> PathBuf {
        if let Some(path) = self.install_dir.as_ref().filter(|path| path.is_absolute()) {
            return path.clone();
        }
        settings_dir.to_path_buf()
    }

    pub fn available(&self, settings_dir: &Path) -> bool {
        self.enabled && installed(&self.install_dir(settings_dir))
    }
}

pub struct Availability(bool);

impl gpui::Global for Availability {}

impl Availability {
    pub fn init(cx: &mut gpui::App) {
        if !cx.has_global::<Self>() {
            let available = directory().is_some_and(|root| config(&root).available(&root));
            cx.set_global(Self(available));
        }
    }

    pub fn get(cx: &gpui::App) -> bool {
        cx.try_global::<Self>().is_some_and(|state| state.0)
    }

    pub fn refresh(root: &Path, config: &Config, cx: &mut gpui::App) {
        let available = config.available(root);
        if cx.try_global::<Self>().map(|state| state.0) != Some(available) {
            cx.set_global(Self(available));
        }
    }
}

pub fn directory() -> Option<PathBuf> {
    std::env::var_os("ZEPI_USER_DATA_DIR").map(|path| PathBuf::from(path).join("voice"))
}

pub fn config(root: &Path) -> Config {
    fs::read(root.join("settings.json"))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

pub fn save_config(root: &Path, config: &Config) -> Result<()> {
    fs::create_dir_all(root)?;
    let mut file = tempfile::NamedTempFile::new_in(root)?;
    serde_json::to_writer(&mut file, config)?;
    file.persist(root.join("settings.json"))?;
    Ok(())
}

fn present(path: &Path) -> bool {
    path.metadata().is_ok_and(|meta| meta.is_file() && meta.len() > 0)
}

fn cuda_ready(folder: &Path) -> bool {
    CUBLAS.iter().all(|dll| present(&folder.join(dll)))
}

fn engine_files(backend: Backend) -> impl Iterator<Item = &'static str> {
    let cuda = ["ggml-cuda.dll", "cudart64_110.dll"];
    ["whisper-cli.exe", "whisper.dll", "ggml.dll", "ggml-base.dll"]
        .into_iter()
        .chain(cuda.into_iter().filter(move |_| backend == Backend::Cuda))
}

fn engine_ready(folder: &Path, backend: Backend) -> bool {
    engine_files(backend).all(|name| present(&folder.join(name)))
}

fn selected_version(root: &Path) -> String {
    fs::read_to_string(root.join(ACTIVE_VERSION))
        .ok()
        .filter(|value| version_number(value).is_some())
        .unwrap_or_else(|| VERSION.to_owned())
}

pub fn missing_files(root: &Path) -> Vec<String> {
    let version = selected_version(root);
    let mut files = vec![MODEL.to_owned(), VAD.to_owned()];
    for backend in [Backend::Cpu, Backend::Cuda] {
        let folder = backend.folder(&version);
        files.extend(engine_files(backend).map(|name| format!("{folder}/{name}")));
        if backend == Backend::Cuda {
            files.extend(CUBLAS.map(|name| format!("{folder}/{name}")));
        }
    }
    let mut started = root.join(ACTIVE_VERSION).exists();
    files.retain(|name| {
        let path = root.join(name);
        let Ok(meta) = path.metadata() else { return true };
        started = true;
        !meta.is_file() || meta.len() == 0
    });
    if !started
        && ![Backend::Cpu, Backend::Cuda].iter().any(|b| root.join(b.folder(&version)).exists())
    {
        files.clear();
    }
    files
}

fn engines_ready(root: &Path, version: &str) -> bool {
    let cuda = root.join(Backend::Cuda.folder(version));
    engine_ready(&root.join(Backend::Cpu.folder(version)), Backend::Cpu)
        && engine_ready(&cuda, Backend::Cuda)
        && cuda_ready(&cuda)
}

pub fn installed_version(root: &Path) -> Option<String> {
    if !present(&root.join(MODEL)) || !present(&root.join(VAD)) {
        return None;
    }
    let active = selected_version(root);
    if engines_ready(root, &active) {
        return Some(active);
    }
    (active != VERSION && engines_ready(root, VERSION)).then(|| VERSION.to_owned())
}

pub fn installed(root: &Path) -> bool {
    installed_version(root).is_some()
}

async fn install_engine(
    root: &Path,
    backend: Backend,
    version: &str,
    tag: &str,
    asset: &Asset,
    reuse_cuda: Option<&Path>,
) -> Result<()> {
    let folder = root.join(backend.folder(version));
    let ready = engine_ready(&folder, backend);
    if ready && (backend == Backend::Cpu || cuda_ready(&folder)) {
        return Ok(());
    }
    let stage = tempfile::tempdir_in(root)?;
    if !ready {
        let zip = stage.path().join(&asset.name);
        download(
            &format!("{RELEASES}/download/{tag}/{}", asset.name),
            &zip,
            asset.hash()?,
        )?;
        let extracted = stage.path().join("extracted");
        fs::create_dir(&extracted)?;
        util::archive::extract_zip(&extracted, futures::io::AllowStdIo::new(File::open(&zip)?))
            .await?;
        let binary_dir = [extracted.join("Release"), extracted]
            .into_iter()
            .find(|dir| dir.join("whisper-cli.exe").is_file())
            .context("The package does not contain whisper-cli.exe")?;
        fs::create_dir_all(&folder)?;
        for entry in fs::read_dir(binary_dir)? {
            let entry = entry?;
            if entry.file_type()?.is_file()
                && (entry.file_name() == "whisper-cli.exe"
                    || entry
                        .path()
                        .extension()
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("dll")))
            {
                let target = folder.join(entry.file_name());
                if !present(&target) {
                    fs::rename(entry.path(), target)?;
                }
            }
        }
        ensure!(engine_ready(&folder, backend), "Whisper files missing after extraction. Check antivirus quarantine.");
    }
    if backend == Backend::Cuda && !cuda_ready(&folder) {
        if let Some(previous) = reuse_cuda.filter(|dir| cuda_ready(dir)) {
            for dll in CUBLAS {
                let target = folder.join(dll);
                if !present(&target) {
                    fs::copy(previous.join(dll), stage.path().join(dll))?;
                    fs::rename(stage.path().join(dll), target)?;
                }
            }
            return Ok(());
        }
        let archive = "libcublas-windows-x86_64-11.11.3.6-archive";
        let zip = stage.path().join(format!("{archive}.zip"));
        download(
            &format!("https://developer.download.nvidia.com/compute/cuda/redist/libcublas/windows-x86_64/{archive}.zip"),
            &zip,
            "67b0934a6359e4ee26fff823c356021589d392c4fd49ca12624f570edc08e2b9",
        ).context("Downloading NVIDIA cuBLAS")?;
        util::archive::extract_zip(
            stage.path(),
            futures::io::AllowStdIo::new(File::open(&zip)?),
        )
        .await?;
        let bin = stage.path().join(archive).join("bin");
        ensure!(
            CUBLAS.iter().all(|dll| bin.join(dll).is_file()),
            "The NVIDIA archive is missing cuBLAS libraries"
        );
        for dll in CUBLAS {
            let target = folder.join(dll);
            if !present(&target) {
                if let Err(error) = fs::rename(bin.join(dll), &target) {
                    if !present(&target) {
                        return Err(error.into());
                    }
                }
            }
        }
    }
    Ok(())
}

pub async fn install(root: &Path) -> Result<()> {
    fs::create_dir_all(root)?;
    let version = selected_version(root);
    if version != VERSION {
        if !engines_ready(root, &version) {
            let release = release_assets(&version)?;
            for (backend, asset) in [(Backend::Cpu, &release.cpu), (Backend::Cuda, &release.cuda)] {
                install_engine(root, backend, &version, &release.tag, asset, None).await?;
            }
        }
    } else {
        let tag = format!("v{VERSION}");
        for (backend, name, digest) in [
            (
                Backend::Cpu,
                CPU_ZIP,
                "sha256:49dcc16de826f20bd53d44f947a1ae49dfa81f86cad67a64d80820cb192d674a",
            ),
            (
                Backend::Cuda,
                CUDA_ZIPS[1],
                "sha256:1776668730f5594a0b15f930225779e863dd8280397f9ee7c6e47ccf82bbb203",
            ),
        ] {
            install_engine(
                root,
                backend,
                VERSION,
                &tag,
                &Asset {
                    name: name.into(),
                    digest: Some(digest.into()),
                },
                None,
            )
            .await?;
        }
    }
    let stage = tempfile::tempdir_in(root)?;
    for (name, url, hash) in [
        (
            MODEL,
            "https://huggingface.co/ggerganov/whisper.cpp/resolve/98aa99a0a9db05ae2342309f5096248665f7cba3/ggml-large-v3-turbo-q5_0.bin?download=true",
            "394221709cd5ad1f40c46e6031ca61bce88931e6e088c188294c6d5a55ffa7e2",
        ),
        (
            VAD,
            "https://huggingface.co/ggml-org/whisper-vad/resolve/main/ggml-silero-v6.2.0.bin?download=true",
            "2aa269b785eeb53a82983a20501ddf7c1d9c48e33ab63a41391ac6c9f7fb6987",
        ),
    ] {
        let target = root.join(name);
        if !present(&target) {
            let file = stage.path().join(name);
            download(url, &file, hash)?;
            if let Err(error) = fs::rename(file, &target) {
                if !present(&target) {
                    return Err(error.into());
                }
            }
        }
    }
    let missing = missing_files(root);
    ensure!(missing.is_empty() && installed_version(root).is_some(),
        "Missing files after installation: {}. Check antivirus quarantine.", missing.join(", "));
    Ok(())
}

fn system_curl() -> Result<PathBuf> {
    Ok(
        PathBuf::from(std::env::var_os("SystemRoot").context("Windows directory is unavailable")?)
            .join("System32")
            .join("curl.exe"),
    )
}

#[derive(Clone, Deserialize)]
struct Asset {
    name: String,
    digest: Option<String>,
}

impl Asset {
    fn hash(&self) -> Result<&str> {
        self.digest
            .as_deref()
            .and_then(|value| value.strip_prefix("sha256:"))
            .filter(|hash| hash.len() == 64 && hash.bytes().all(|byte| byte.is_ascii_hexdigit()))
            .context("The Windows package has no valid SHA-256 digest")
    }
}

#[derive(Deserialize)]
struct Release {
    tag_name: String,
    body: Option<String>,
    assets: Vec<Asset>,
}

impl Release {
    fn windows_assets(&self) -> Option<(Asset, Asset)> {
        let cpu = self
            .assets
            .iter()
            .find(|asset| asset.name == CPU_ZIP && asset.hash().is_ok())?;
        let cuda = self
            .assets
            .iter()
            .find(|asset| CUDA_ZIPS.contains(&asset.name.as_str()) && asset.hash().is_ok())?;
        Some((cpu.clone(), cuda.clone()))
    }
}

fn linked_build(body: &str) -> Option<&str> {
    let suffix = format!("({RELEASES}/tag/");
    body.lines().find_map(|line| {
        let (label, link) = line
            .trim()
            .strip_prefix("**Nightly build:** [")?
            .split_once(']')?;
        let tag = link.strip_prefix(&suffix)?.strip_suffix(')')?;
        let number = tag.strip_prefix('b')?;
        (label == tag && !number.is_empty() && number.bytes().all(|b| b.is_ascii_digit()))
            .then_some(tag)
    })
}

#[derive(Clone)]
pub struct EngineUpdate {
    pub version: String,
    tag: String,
    cpu: Asset,
    cuda: Asset,
}

pub fn check_update(installed: &str) -> Result<Option<EngineUpdate>> {
    // The public releases/latest redirect has no API rate limit, so an up-to-date
    // install is reported even when api.github.com is throttled on a shared IP.
    let latest = latest_release_tag()?;
    let Some(version) = newer_release(&latest, installed)? else {
        return Ok(None);
    };
    release_assets(version).map(Some)
}

fn release_assets(version: &str) -> Result<EngineUpdate> {
    let stable = read_release(&format!("tags/v{version}"))?;
    ensure!(stable.tag_name == format!("v{version}"), "Unexpected Whisper version");
    let (tag, assets) = if let Some(assets) = stable.windows_assets() {
        (stable.tag_name.clone(), assets)
    } else {
        let build = stable
            .body
            .as_deref()
            .and_then(linked_build)
            .context("The newer Whisper release has no compatible Windows packages")?;
        let release = read_release(&format!("tags/{build}"))?;
        ensure!(
            release.tag_name == build,
            "GitHub returned an unexpected Whisper build"
        );
        (
            build.to_owned(),
            release.windows_assets().context(
                "The newer Whisper build has no compatible Windows packages with SHA-256 digests",
            )?,
        )
    };
    Ok(EngineUpdate {
        version: version.into(),
        tag,
        cpu: assets.0,
        cuda: assets.1,
    })
}

pub async fn update(root: &Path, update: &EngineUpdate) -> Result<()> {
    let current = installed_version(root).context("Install the voice input files first")?;
    if newer_release(&format!("v{}", update.version), &current)?.is_none() {
        return Ok(());
    }
    let cuda = root.join(Backend::Cuda.folder(&current));
    install_engine(
        root,
        Backend::Cpu,
        &update.version,
        &update.tag,
        &update.cpu,
        None,
    )
    .await
    .context("Updating the CPU engine")?;
    install_engine(
        root,
        Backend::Cuda,
        &update.version,
        &update.tag,
        &update.cuda,
        Some(&cuda),
    )
    .await
    .context("Updating the NVIDIA CUDA engine")?;
    ensure!(
        engines_ready(root, &update.version) && present(&root.join(MODEL)) && present(&root.join(VAD)),
        "The updated Whisper engines are incomplete"
    );
    let mut active = tempfile::NamedTempFile::new_in(root)?;
    active.write_all(update.version.as_bytes())?;
    active.persist(root.join(ACTIVE_VERSION))?;
    Ok(())
}

fn redirect_tag(url: &str) -> Option<&str> {
    let tag = url.split("/tag/").nth(1)?.trim_end_matches('/');
    (!tag.is_empty()).then_some(tag)
}

fn latest_release_tag() -> Result<String> {
    let response = util::command::new_std_command(system_curl()?)
        .args([
            "-q",
            "--fail",
            "--silent",
            "--show-error",
            "--proto",
            "=https",
            "--connect-timeout",
            "5",
            "--max-time",
            "15",
            "--user-agent",
            "Zepi",
            "--output",
            "NUL",
            "--write-out",
            "%{redirect_url}",
        ])
        .arg(format!("{RELEASES}/latest"))
        .stdin(Stdio::null())
        .stderr(Stdio::piped())
        .output()?;
    ensure!(
        response.status.success(),
        "Could not reach GitHub. Try again later."
    );
    let url = String::from_utf8(response.stdout).context("GitHub returned an invalid redirect")?;
    redirect_tag(&url)
        .map(str::to_owned)
        .context("GitHub returned an unexpected releases/latest redirect")
}

fn read_release(endpoint: &str) -> Result<Release> {
    let response = util::command::new_std_command(system_curl()?)
        .args([
            "-q",
            "--fail",
            "--silent",
            "--show-error",
            "--proto",
            "=https",
            "--connect-timeout",
            "5",
            "--max-time",
            "15",
            "--max-filesize",
            "1048576",
            "--user-agent",
            "Zepi",
            "--header",
            "Accept: application/vnd.github+json",
        ])
        .arg(format!(
            "https://api.github.com/repos/ggml-org/whisper.cpp/releases/{endpoint}"
        ))
        .stdin(Stdio::null())
        .stderr(Stdio::piped())
        .output()?;
    if !response.status.success() {
        let stderr = String::from_utf8_lossy(&response.stderr);
        if stderr.contains("403") || stderr.contains("429") {
            bail!("GitHub API rate limit reached for this network. Try again later.");
        }
        bail!("Could not reach GitHub. Try again later.");
    }
    serde_json::from_slice(&response.stdout).context("GitHub returned invalid release information")
}

fn version_number(value: &str) -> Option<[u32; 3]> {
    if !value
        .bytes()
        .all(|byte| byte.is_ascii_digit() || byte == b'.')
    {
        return None;
    }
    let mut parts = value.split('.');
    let result = [
        parts.next()?.parse().ok()?,
        parts.next()?.parse().ok()?,
        parts.next()?.parse().ok()?,
    ];
    parts.next().is_none().then_some(result)
}

fn newer_release<'a>(tag: &'a str, installed: &str) -> Result<Option<&'a str>> {
    let latest = tag
        .strip_prefix('v')
        .context("Unexpected Whisper release tag")?;
    let recent = version_number(latest).context("Unexpected Whisper release version")?;
    let current = version_number(installed).context("Unexpected installed Whisper version")?;
    Ok((recent > current).then_some(latest))
}

fn download(url: &str, file: &Path, hash: &str) -> Result<()> {
    let status = util::command::new_std_command(system_curl()?)
        .args([
            "-q",
            "--fail",
            "--location",
            "--silent",
            "--proto",
            "=https",
            "--proto-redir",
            "=https",
            "--connect-timeout",
            "15",
            "--max-time",
            "600",
            "--speed-limit",
            "32768",
            "--speed-time",
            "30",
            "--output",
        ])
        .arg(file)
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()?;
    ensure!(
        status.success(),
        "Download failed ({status}). Check your connection and retry."
    );
    let mut sha = Sha256::new();
    io::copy(&mut File::open(file)?, &mut sha)?;
    ensure!(
        format!("{:x}", sha.finalize()).eq_ignore_ascii_case(hash),
        "The downloaded file failed SHA-256 verification"
    );
    Ok(())
}

#[derive(Default)]
struct Captured {
    samples: Vec<f32>,
    error: Option<cpal::Error>,
}

impl Captured {
    fn stream_error(&mut self, error: cpal::Error) {
        if error.kind() != ErrorKind::Xrun {
            self.error = Some(error);
        }
    }
}

pub struct Recording {
    stream: cpal::Stream,
    captured: Arc<Mutex<Captured>>,
    rate: u32,
}

impl Recording {
    pub fn start(device: Option<&DeviceId>) -> Result<Self> {
        let device = crate::resolve_device(device, true).context(
            "No usable microphone. Check Windows microphone permissions and audio settings.",
        )?;
        let supported = device.default_input_config()?;
        let format = supported.sample_format();
        let config = supported.config();
        let captured = Arc::new(Mutex::new(Captured::default()));
        let stream = match format {
            SampleFormat::F32 => input::<f32>(&device, &config, &captured),
            SampleFormat::I16 => input::<i16>(&device, &config, &captured),
            SampleFormat::I24 => input::<cpal::I24>(&device, &config, &captured),
            SampleFormat::I32 => input::<i32>(&device, &config, &captured),
            SampleFormat::U16 => input::<u16>(&device, &config, &captured),
            _ => bail!("Unsupported microphone format: {format:?}"),
        }
        .context("Cannot open the microphone. Check Windows microphone permissions.")?;
        stream.play()?;
        Ok(Self {
            stream,
            captured,
            rate: config.sample_rate,
        })
    }

    pub fn stop(self) -> Result<Clip> {
        drop(self.stream);
        let mut captured = self.captured.lock();
        if let Some(error) = captured.error.take() {
            bail!("Microphone recording failed: {error}");
        }
        Ok(Clip {
            samples: std::mem::take(&mut captured.samples),
            rate: self.rate,
        })
    }
}

fn input<T: SizedSample>(
    device: &cpal::Device,
    config: &cpal::StreamConfig,
    captured: &Arc<Mutex<Captured>>,
) -> Result<cpal::Stream>
where
    f32: FromSample<T>,
{
    let error = captured.clone();
    let captured = captured.clone();
    let channels = config.channels as usize;
    let max = (config.sample_rate * MAX_SECONDS) as usize;
    Ok(device.build_input_stream(
        *config,
        move |data: &[T], _| {
            let mut state = captured.lock();
            let remaining = max.saturating_sub(state.samples.len());
            state
                .samples
                .extend(data.chunks_exact(channels).take(remaining).map(|frame| {
                    frame
                        .iter()
                        .map(|sample| sample.to_sample::<f32>())
                        .sum::<f32>()
                        / channels as f32
                }));
        },
        move |e| error.lock().stream_error(e),
        None,
    )?)
}

pub struct Clip {
    samples: Vec<f32>,
    rate: u32,
}

pub fn transcribe(settings_dir: &Path, config: Config, clip: Clip) -> Result<String> {
    let root = config.install_dir(settings_dir);
    let version = installed_version(&root)
        .context("Download the voice input files in Settings → AI → Voice input")?;
    if clip.samples.len() < clip.rate as usize / 5 {
        return Ok(String::new());
    }
    let pcm: Vec<_> = SamplesBuffer::new(nz!(1), clip.rate.try_into()?, clip.samples)
        .constant_samplerate(nz!(16000))
        .map(|sample| sample.to_sample::<i16>())
        .collect();
    fs::create_dir_all(settings_dir)?;
    let stage = tempfile::tempdir_in(settings_dir)?;
    let input = stage.path().join("input.wav");
    let result = stage.path().join("result");
    write_wav(BufWriter::new(File::create(&input)?), &pcm)?;
    let exe = root
        .join(config.backend.folder(&version))
        .join("whisper-cli.exe");
    let mut command = util::command::new_std_command(&exe);
    command
        .current_dir(exe.parent().context("Invalid Whisper directory")?)
        .arg("-m")
        .arg(root.join(MODEL))
        .arg("-f")
        .arg(input)
        .args([
            "-l",
            config.language.code(),
            "-t",
            "6",
            "-nf",
            "--vad",
            "-vm",
        ])
        .arg(root.join(VAD))
        .args(["-oj", "-of"])
        .arg(&result);
    if config.backend == Backend::Cpu {
        let context = (pcm.len() / 320)
            .next_multiple_of(32)
            .saturating_add(32)
            .clamp(512, 1500);
        command.args(["-ng", "-ac", &context.to_string()]);
    }
    let diagnostics = stage.path().join("whisper.log");
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(File::create(&diagnostics)?))
        .spawn()
        .context("Could not start whisper.cpp")?;
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        if let Some(status) = child.try_wait()? {
            ensure!(
                status.success(),
                "whisper.cpp failed ({status}). If using CUDA, check the NVIDIA driver or switch to CPU."
            );
            break;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            bail!("Transcription timed out. Try a shorter recording or switch to NVIDIA CUDA.");
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    if config.backend == Backend::Cuda {
        let diagnostics = fs::read(&diagnostics)?;
        ensure!(
            String::from_utf8_lossy(&diagnostics).contains("whisper_backend_init_gpu: using CUDA"),
            "CUDA did not initialize. Check the NVIDIA driver or switch to CPU."
        );
    }
    #[derive(Deserialize)]
    struct Segment {
        text: String,
    }
    #[derive(Deserialize)]
    struct Transcript {
        transcription: Vec<Segment>,
    }
    let doc: Transcript = serde_json::from_reader(File::open(result.with_extension("json"))?)?;
    Ok(doc
        .transcription
        .iter()
        .map(|part| part.text.as_str())
        .collect::<String>()
        .trim()
        .to_owned())
}

fn write_wav(mut file: impl Write, samples: &[i16]) -> Result<()> {
    let len = (samples.len() * 2) as u32;
    file.write_all(b"RIFF")?;
    file.write_all(&(36 + len).to_le_bytes())?;
    file.write_all(b"WAVEfmt \x10\0\0\0\x01\0\x01\0")?;
    file.write_all(&RATE.to_le_bytes())?;
    file.write_all(&(RATE * 2).to_le_bytes())?;
    file.write_all(b"\x02\0\x10\0data")?;
    file.write_all(&len.to_le_bytes())?;
    for sample in samples {
        file.write_all(&sample.to_le_bytes())?;
    }
    file.flush()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn install_folder_defaults_to_the_voice_settings_dir() {
        let settings_dir = Path::new(r"C:\Zepi\voice");
        let config: Config = serde_json::from_str(r#"{"backend":"cuda","language":"en"}"#).unwrap();
        assert_eq!(config.install_dir(settings_dir), settings_dir);
        assert!(
            config.enabled && config.backend == Backend::Cuda && config.language == Language::En
        );

        let chosen = Path::new(r"D:\Voice models");
        let config = Config {
            enabled: false,
            install_dir: Some(chosen.to_owned()),
            ..config
        };
        let reloaded: Config =
            serde_json::from_slice(&serde_json::to_vec(&config).unwrap()).unwrap();
        assert_eq!(reloaded.install_dir(settings_dir), chosen);
        assert!(!reloaded.enabled);
    }

    #[test]
    fn voice_input_requires_both_engines_and_must_be_enabled() {
        let temp = tempfile::tempdir().unwrap();
        let root = &temp.path().join("voice");
        let mut config = Config::default();
        let cpu = root.join(Backend::Cpu.folder(VERSION));
        let cuda = root.join(Backend::Cuda.folder(VERSION));
        fs::create_dir_all(&cpu).unwrap();
        fs::create_dir_all(&cuda).unwrap();
        assert!(missing_files(root).contains(&MODEL.to_owned()));
        for file in [root.join(MODEL), root.join(VAD)].into_iter()
            .chain(engine_files(Backend::Cpu).map(|file| cpu.join(file)))
            .chain(engine_files(Backend::Cuda).map(|file| cuda.join(file)))
            .chain(CUBLAS.map(|dll| cuda.join(dll)))
        {
            assert!(!config.available(root));
            fs::write(file, b"ok").unwrap();
        }
        assert!(missing_files(root).is_empty());
        fs::write(cpu.join("whisper.dll"), b"").unwrap();
        assert_eq!(missing_files(root), [format!("{}/whisper.dll", Backend::Cpu.folder(VERSION))]);
        assert!(!config.available(root));
        fs::write(cpu.join("whisper.dll"), b"ok").unwrap();
        assert!(config.available(root));
        config.backend = Backend::Cuda;
        assert!(config.available(root));
        config.enabled = false;
        assert!(!config.available(root));
        assert!(installed(root));
    }

    #[test]
    fn latest_tag_is_read_from_the_public_redirect() {
        assert_eq!(
            redirect_tag("https://github.com/ggml-org/whisper.cpp/releases/tag/v1.9.6"),
            Some("v1.9.6")
        );
        assert_eq!(redirect_tag("https://github.com/ggml-org/whisper.cpp/releases"), None);
        assert_eq!(redirect_tag("https://github.com/ggml-org/whisper.cpp/releases/tag/"), None);
    }

    #[test]
    fn update_check_only_reports_newer_stable_versions() {
        let installed = "1.9.2";
        assert_eq!(newer_release("v1.9.2", installed).unwrap(), None);
        assert_eq!(newer_release("v1.9.1", installed).unwrap(), None);
        assert_eq!(newer_release("v1.10.0", installed).unwrap(), Some("1.10.0"));
        assert!(newer_release("v1.10.0-rc.1", installed).is_err());
        assert!(newer_release("not a version", installed).is_err());
    }

    #[test]
    fn update_uses_only_the_linked_build_with_verified_windows_assets() {
        let notes = format!("**Nightly build:** [b5907]({RELEASES}/tag/b5907)\r\n");
        assert_eq!(linked_build(&notes), Some("b5907"));
        assert_eq!(
            linked_build(&notes.replace("github.com", "example.com")),
            None
        );
        assert_eq!(
            linked_build(&format!(
                "**Nightly build:** [b5907]({RELEASES}/tag/b5907/../b1)"
            )),
            None
        );

        let mut release = Release {
            tag_name: "b5907".into(),
            body: None,
            assets: [CPU_ZIP, CUDA_ZIPS[0]]
                .map(|name| Asset {
                    name: name.into(),
                    digest: Some(format!("sha256:{}", "a".repeat(64))),
                })
                .into(),
        };
        assert!(release.windows_assets().is_some());
        release.assets[1].digest = None;
        assert!(release.windows_assets().is_none());
    }

    #[test]
    fn incomplete_update_keeps_the_previous_engines_active() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let next = "2.0.0";
        for version in [VERSION, next] {
            for backend in [Backend::Cpu, Backend::Cuda] {
                let folder = root.join(backend.folder(version));
                fs::create_dir(&folder).unwrap();
                for name in engine_files(backend) {
                    fs::write(folder.join(name), b"ok").unwrap();
                }
            }
        }
        for model in [MODEL, VAD] {
            fs::write(root.join(model), b"ok").unwrap();
        }
        for dll in CUBLAS {
            fs::write(root.join(Backend::Cuda.folder(VERSION)).join(dll), b"ok").unwrap();
        }
        fs::write(root.join(ACTIVE_VERSION), next).unwrap();
        assert_eq!(installed_version(root).as_deref(), Some(VERSION));
        for dll in CUBLAS {
            fs::write(root.join(Backend::Cuda.folder(next)).join(dll), b"ok").unwrap();
        }
        assert_eq!(installed_version(root).as_deref(), Some(next));
    }

    #[test]
    fn buffer_discontinuities_do_not_fail_recordings() {
        let mut captured = Captured::default();
        captured.stream_error(ErrorKind::Xrun.into());
        assert!(captured.error.is_none());

        captured.stream_error(ErrorKind::DeviceNotAvailable.into());
        captured.stream_error(ErrorKind::Xrun.into());
        assert_eq!(
            captured.error.unwrap().kind(),
            ErrorKind::DeviceNotAvailable
        );
    }

    #[test]
    fn wav_is_mono_16khz_pcm() {
        let mut bytes = Vec::new();
        write_wav(&mut bytes, &[0, -1234]).unwrap();
        assert_eq!(&bytes[..12], b"RIFF\x28\0\0\0WAVE");
        assert_eq!(&bytes[22..28], b"\x01\0\x80\x3e\0\0");
        assert_eq!(&bytes[34..], b"\x10\0data\x04\0\0\0\0\0\x2e\xfb");
    }
}
