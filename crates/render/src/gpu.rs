//! The device and queue the renderer draws with: created headless here, or
//! for the viewport on the backends its surface needs ([`Gpu::create`]).
//!
//! **DX12 shaders go through DXC when one is found** ([`find_dxc`]). wgpu's
//! default otherwise falls back, silently, to Microsoft's old FXC compiler,
//! whose code is 3–4× slower for these impostor shaders (crate `CLAUDE.md`,
//! third PR). The app ships `dxcompiler.dll` next to its executable
//! (product owner, 2026-11-29); dev machines use the Windows SDK's.

use std::fmt;
use std::path::{Path, PathBuf};

/// A wgpu device, its queue and what it runs on.
#[derive(Debug, Clone)]
pub struct Gpu {
    pub device: wgpu::Device,
    pub queue: wgpu::Queue,
    pub adapter: wgpu::AdapterInfo,
    /// The `dxcompiler.dll` DX12 shaders are compiled with; `None` on other
    /// backends, or when wgpu's default compiler is used (FXC, unless a
    /// `dxcompiler.dll` is on the `PATH`).
    pub dxc: Option<PathBuf>,
}

/// The environment variable naming a `dxcompiler.dll` to use.
pub const DXC_ENV: &str = "MOLD_DXC_PATH";
/// The oldest Windows SDK whose `dxcompiler.dll` is used: wgpu needs DXC
/// 1.8.2502 or later (shader model 6.8).
const MIN_SDK: [u32; 4] = [10, 0, 26100, 0];

/// The `dxcompiler.dll` to compile DX12 shaders with, the first that exists
/// of: [`DXC_ENV`]; next to the running executable (where the app ships
/// it); the newest Windows SDK's (10.0.26100 or later, for development).
/// `None` off Windows or where there is none.
pub fn find_dxc() -> Option<PathBuf> {
    if !cfg!(windows) {
        return None;
    }
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf));
    let sdk_bin = std::env::var_os("ProgramFiles(x86)").map(|dir| {
        PathBuf::from(dir)
            .join("Windows Kits")
            .join("10")
            .join("bin")
    });
    find_dxc_in(
        std::env::var_os(DXC_ENV).map(PathBuf::from),
        exe_dir,
        sdk_bin,
        sdk_arch(),
    )
}

/// The Windows SDK's directory name for this architecture.
fn sdk_arch() -> &'static str {
    match std::env::consts::ARCH {
        "aarch64" => "arm64",
        "x86" => "x86",
        _ => "x64",
    }
}

fn find_dxc_in(
    explicit: Option<PathBuf>,
    exe_dir: Option<PathBuf>,
    sdk_bin: Option<PathBuf>,
    arch: &str,
) -> Option<PathBuf> {
    const DLL: &str = "dxcompiler.dll";
    if let Some(path) = explicit.filter(|p| p.is_file()) {
        return Some(path);
    }
    if let Some(path) = exe_dir.map(|d| d.join(DLL)).filter(|p| p.is_file()) {
        return Some(path);
    }
    let sdk_bin = sdk_bin?;
    let mut versions: Vec<([u32; 4], PathBuf)> = std::fs::read_dir(&sdk_bin)
        .ok()?
        .filter_map(|entry| {
            let entry = entry.ok()?;
            let name = entry.file_name().into_string().ok()?;
            let parts: Vec<u32> = name
                .split('.')
                .map(|p| p.parse().ok())
                .collect::<Option<_>>()?;
            let version: [u32; 4] = parts.try_into().ok()?;
            let dll = entry.path().join(arch).join(DLL);
            (version >= MIN_SDK && dll.is_file()).then_some((version, dll))
        })
        .collect();
    versions.sort();
    versions.pop().map(|(_, dll)| dll)
}

/// An instance on `backends`, DX12 shaders compiled with the DXC at `dxc`
/// (wgpu's default when `None`).
fn instance(backends: wgpu::Backends, dxc: Option<&Path>) -> wgpu::Instance {
    let mut descriptor = wgpu::InstanceDescriptor {
        backends,
        ..wgpu::InstanceDescriptor::new_without_display_handle()
    };
    if let Some(dxc) = dxc {
        descriptor.backend_options.dx12.shader_compiler = wgpu::Dx12Compiler::DynamicDxc {
            dxc_path: dxc.to_string_lossy().into_owned(),
        };
    }
    wgpu::Instance::new(descriptor)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GpuError {
    /// No adapter on these backends: expected on CI runners without a GPU.
    NoAdapter(String),
    /// The adapter lacks something the impostor pipelines need.
    Unsupported(String),
    /// `request_device` failed.
    Device(String),
}

impl fmt::Display for GpuError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoAdapter(why) => write!(f, "no wgpu adapter: {why}"),
            Self::Unsupported(why) => write!(f, "the wgpu adapter cannot run mold-render: {why}"),
            Self::Device(why) => write!(f, "creating the wgpu device: {why}"),
        }
    }
}

impl std::error::Error for GpuError {}

impl Gpu {
    /// A device for offscreen rendering (tests, CLI) on the native primary
    /// backends (Vulkan, Metal, DX12; not GL), or those named in
    /// `WGPU_BACKEND` (e.g. `dx12`, to measure what the Windows viewport
    /// uses). Fails with [`GpuError::NoAdapter`] where there is no GPU, e.g.
    /// on CI runners.
    pub fn headless() -> Result<Self, GpuError> {
        let backends = wgpu::Backends::from_env().unwrap_or(wgpu::Backends::PRIMARY);
        Self::create(backends, "mold-render (headless)").map(|(_, gpu)| gpu)
    }

    /// An instance on `backends` and a device on its high-performance
    /// adapter. DX12 shaders go through DXC when [`find_dxc`] finds one; if
    /// that DXC gives no adapter (it fails to load), wgpu's default compiler
    /// is used instead. When DX12 is one of several backends, the others are
    /// tried first, so a headless device is the same backend on every run
    /// (Vulkan on Windows).
    pub fn create(
        backends: wgpu::Backends,
        label: &str,
    ) -> Result<(wgpu::Instance, Self), GpuError> {
        // The Vulkan loader fails now and then ("drivers/libraries could not
        // be loaded") when threads create instances at once, as parallel
        // tests do: one device is created at a time per process.
        static CREATING: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _one_at_a_time = CREATING.lock().unwrap_or_else(|e| e.into_inner());
        Self::create_unlocked(backends, label)
    }

    fn create_unlocked(
        backends: wgpu::Backends,
        label: &str,
    ) -> Result<(wgpu::Instance, Self), GpuError> {
        let others = backends - wgpu::Backends::DX12;
        if backends.contains(wgpu::Backends::DX12) && !others.is_empty() {
            if let Ok(found) = Self::create_unlocked(others, label) {
                return Ok(found);
            }
            return Self::create_unlocked(wgpu::Backends::DX12, label);
        }
        if backends.contains(wgpu::Backends::DX12)
            && let Some(dxc) = find_dxc()
        {
            let with_dxc = instance(backends, Some(&dxc));
            match Self::from_instance(&with_dxc, None, label) {
                Ok(mut gpu) => {
                    if gpu.adapter.backend == wgpu::Backend::Dx12 {
                        gpu.dxc = Some(dxc);
                    }
                    return Ok((with_dxc, gpu));
                }
                Err(error) => eprintln!(
                    "mold-render: DXC at {} gave no device ({error}); \
                     DX12 shaders fall back to wgpu's default compiler",
                    dxc.display()
                ),
            }
        }
        let default = instance(backends, None);
        Self::from_instance(&default, None, label).map(|gpu| (default, gpu))
    }

    /// A device on `instance`'s high-performance adapter, able to present to
    /// `compatible_surface` if one is given.
    pub fn from_instance(
        instance: &wgpu::Instance,
        compatible_surface: Option<&wgpu::Surface<'_>>,
        label: &str,
    ) -> Result<Self, GpuError> {
        let adapter = block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::HighPerformance,
            compatible_surface,
            ..Default::default()
        }))
        .map_err(|e| GpuError::NoAdapter(e.to_string()))?;
        let downlevel = adapter.get_downlevel_capabilities();
        if !downlevel
            .flags
            .contains(wgpu::DownlevelFlags::VERTEX_STORAGE)
        {
            return Err(GpuError::Unsupported(format!(
                "{} has no storage buffers in vertex shaders",
                adapter.get_info().name
            )));
        }
        let limits = adapter.limits();
        // The scene's buffers are storage bindings as large as the arena.
        let required_limits = wgpu::Limits {
            max_storage_buffer_binding_size: limits.max_storage_buffer_binding_size,
            max_buffer_size: limits.max_buffer_size,
            ..wgpu::Limits::default()
        };
        let (device, queue) = block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            label: Some(label),
            required_limits,
            ..Default::default()
        }))
        .map_err(|e| GpuError::Device(e.to_string()))?;
        Ok(Self {
            device,
            queue,
            adapter: adapter.get_info(),
            dxc: None,
        })
    }

    /// "NVIDIA GeForce RTX 5060 Laptop GPU (Vulkan)", or for DX12 with the
    /// shader compiler: "… (Dx12, DXC)" / "… (Dx12, default compiler)".
    pub fn adapter_name(&self) -> String {
        let compiler = match (self.adapter.backend, &self.dxc) {
            (wgpu::Backend::Dx12, Some(_)) => ", DXC",
            (wgpu::Backend::Dx12, None) => ", default compiler",
            _ => "",
        };
        format!(
            "{} ({:?}{compiler})",
            self.adapter.name, self.adapter.backend
        )
    }

    /// Blocks until all submitted work has finished.
    pub fn wait(&self) {
        self.device
            .poll(wgpu::PollType::wait_indefinitely())
            .expect("waiting for the GPU");
    }
}

/// wgpu's native futures are ready on first poll or soon after; no executor
/// needed.
pub(crate) fn block_on<F: Future>(future: F) -> F::Output {
    let mut future = std::pin::pin!(future);
    let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
    loop {
        if let std::task::Poll::Ready(value) = future.as_mut().poll(&mut cx) {
            return value;
        }
        std::thread::yield_now();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fresh directory under the system temp dir.
    fn scratch(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("mold-render-dxc-{name}-{}", std::process::id()));
        std::fs::remove_dir_all(&dir).ok();
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn touch(path: &Path) -> PathBuf {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, b"").unwrap();
        path.to_path_buf()
    }

    #[test]
    fn dxc_is_found_explicit_first_then_beside_the_exe_then_the_newest_recent_sdk() {
        let root = scratch("order");
        let sdk = root.join("bin");
        let old = touch(&sdk.join("10.0.22621.0").join("x64").join("dxcompiler.dll"));
        let recent = touch(&sdk.join("10.0.26100.0").join("x64").join("dxcompiler.dll"));
        let newer = touch(&sdk.join("10.0.27000.0").join("x64").join("dxcompiler.dll"));
        touch(
            &sdk.join("10.0.28000.0")
                .join("arm64")
                .join("dxcompiler.dll"),
        );
        std::fs::create_dir_all(sdk.join("not-a-version")).unwrap();
        let exe_dir = root.join("app");
        let explicit = touch(&root.join("custom").join("dxcompiler.dll"));

        let find = |explicit: Option<&PathBuf>| {
            find_dxc_in(
                explicit.cloned(),
                Some(exe_dir.clone()),
                Some(sdk.clone()),
                "x64",
            )
        };
        // Newest SDK at or above 10.0.26100, for this architecture.
        assert_eq!(find(None), Some(newer.clone()));
        std::fs::remove_file(&newer).unwrap();
        assert_eq!(find(None), Some(recent.clone()));
        // Beside the executable beats the SDK.
        let shipped = touch(&exe_dir.join("dxcompiler.dll"));
        assert_eq!(find(None), Some(shipped));
        // The environment variable beats both, if the file exists.
        assert_eq!(find(Some(&explicit)), Some(explicit.clone()));
        let missing = root.join("nowhere").join("dxcompiler.dll");
        assert_ne!(find(Some(&missing)), Some(missing));
        // Only SDKs older than 26100: none.
        std::fs::remove_file(&recent).unwrap();
        std::fs::remove_file(exe_dir.join("dxcompiler.dll")).unwrap();
        assert_eq!(find(None), None);
        assert!(old.is_file());
        std::fs::remove_dir_all(&root).ok();
    }
}
