//! Experimental native control-plane ABI. The safe core never loads code.
//!
//! Only explicitly trusted, conforming libraries may be loaded. Native
//! initializers run before symbol negotiation; no process or OS sandbox is
//! implied. The command-only panel session adapter keeps native calls off the UI thread.

pub mod capture;
pub mod measurement;
pub mod panel_session;
pub mod runtime;

use canexus_core::{
    plugin_host::{Capabilities, Kind},
    plugin_package::{
        trust::{ArtifactImage, Pin, Store},
        Manifest, Target,
    },
};
use libloading::Library;
use std::{
    cell::{Cell, RefCell},
    collections::BTreeSet,
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    marker::PhantomData,
    path::{Path, PathBuf},
    rc::Rc,
    sync::atomic::{AtomicU64, Ordering},
};

/// Latest experimental ABI; revision 1 remains supported for command-only plugins.
pub const ABI_VERSION: u32 = 2;
pub const COMMAND_ABI_VERSION: u32 = 1;
pub const MAX_INSTANCES: usize = 16;
const MAX_STAGE_ATTEMPTS: usize = 128;
static NEXT_STAGE: AtomicU64 = AtomicU64::new(1);

type VersionFn = unsafe extern "C" fn() -> u32;
type DescribeFn = unsafe extern "C" fn(*mut u8, u32, *mut u32) -> u32;
type CreateFn = unsafe extern "C" fn(*mut u64) -> u32;
type InvokeFn =
    unsafe extern "C" fn(u64, *const u8, u32, *const u8, u32, *mut u8, u32, *mut u32) -> u32;
type DestroyFn = unsafe extern "C" fn(u64) -> u32;
type CaptureFn = unsafe extern "C" fn(u64, *const u8, u32) -> u32;

fn supported_capabilities(caps: Capabilities) -> bool {
    !caps.discover_capture && !caps.read_capture_health
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    Unapproved,
    WrongTarget,
    UnsupportedCapabilities,
    CaptureUnavailable,
    CaptureTooLarge,
    InvalidRoot,
    StageLimit,
    Io(io::ErrorKind),
    StagedBytesChanged,
    LoadFailed,
    Symbol(&'static str),
    AbiMismatch { actual: u32 },
    DescriptorMismatch,
    PluginStatus(u32),
    InvalidHandle,
    DuplicateHandle,
    Poisoned,
    InstanceLimit,
    UnknownAction,
    RequestTooLarge,
    ReplyBufferTooSmall,
    InvalidReplyLength,
}

impl From<io::Error> for Error {
    fn from(error: io::Error) -> Self {
        Self::Io(error.kind())
    }
}

/// Canonical metadata handshake for ABI 1 and 2, independent of Rust layout.
/// All numbers are little endian; strings have a u16 byte length.
/// Artifact hashes are excluded to avoid a self-referential binary hash.
fn descriptor(manifest: &Manifest) -> Vec<u8> {
    fn string(out: &mut Vec<u8>, value: &str) {
        out.extend_from_slice(&(value.len() as u16).to_le_bytes());
        out.extend_from_slice(value.as_bytes());
    }
    let mut out = Vec::new();
    string(&mut out, manifest.id());
    for part in manifest.version() {
        out.extend_from_slice(&part.to_le_bytes());
    }
    out.extend_from_slice(&manifest.host_contract().to_le_bytes());
    out.push(match manifest.kind() {
        Kind::Protocol => 1,
        Kind::Transport => 2,
        Kind::Format => 3,
        Kind::Panel => 4,
        Kind::Automation => 5,
    });
    let caps = manifest.capabilities();
    out.push(
        u8::from(caps.discover_capture)
            | (u8::from(caps.read_capture_health) << 1)
            | (u8::from(caps.receive_capture) << 2),
    );
    out.extend_from_slice(&(manifest.actions().len() as u16).to_le_bytes());
    for action in manifest.actions() {
        string(&mut out, &action.id);
        string(&mut out, &action.title);
        out.extend_from_slice(&(action.max_request_bytes as u32).to_le_bytes());
        out.extend_from_slice(&(action.max_reply_bytes as u32).to_le_bytes());
    }
    out
}

fn private_root(root: &Path) -> Result<PathBuf, Error> {
    if !root.is_absolute() {
        return Err(Error::InvalidRoot);
    }
    let metadata = fs::symlink_metadata(root)?;
    if !metadata.is_dir() || metadata.file_type().is_symlink() {
        return Err(Error::InvalidRoot);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if metadata.permissions().mode() & 0o077 != 0 {
            return Err(Error::InvalidRoot);
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if metadata.file_attributes() & 0x400 != 0 {
            return Err(Error::InvalidRoot);
        }
    }
    Ok(fs::canonicalize(root)?)
}

fn create_private_dir(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        fs::DirBuilder::new().mode(0o700).create(path)
    }
    #[cfg(not(unix))]
    {
        fs::create_dir(path)
    }
}

/// A unique private load directory. The library must be dropped first.
struct Stage {
    directory: PathBuf,
    file: PathBuf,
}

impl Stage {
    fn create(root: &Path, image: &ArtifactImage) -> Result<Self, Error> {
        let root = private_root(root)?;
        for _ in 0..MAX_STAGE_ATTEMPTS {
            let id = NEXT_STAGE
                .try_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
                .map_err(|_| Error::StageLimit)?;
            let directory = root.join(format!("canexus-native-{}-{id}", std::process::id()));
            match create_private_dir(&directory) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error.into()),
            }
            let stage = Self {
                file: directory.join(image.pin().target().filename()),
                directory,
            };
            let mut file = OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(&stage.file)?;
            file.write_all(image.bytes())?;
            file.sync_all()?;
            drop(file);
            // Compare staged contents to the already verified image, without
            // re-opening the original package or allocating another image.
            let mut file = File::open(&stage.file)?;
            let mut buffer = [0; 16 * 1024];
            for chunk in image.bytes().chunks(buffer.len()) {
                file.read_exact(&mut buffer[..chunk.len()])?;
                if chunk != &buffer[..chunk.len()] {
                    return Err(Error::StagedBytesChanged);
                }
            }
            if file.read(&mut buffer[..1])? != 0 {
                return Err(Error::StagedBytesChanged);
            }
            return Ok(stage);
        }
        Err(Error::StageLimit)
    }
}

impl Drop for Stage {
    fn drop(&mut self) {
        // Best effort, nonrecursive. An owner can inspect retained stages.
        let _ = fs::remove_file(&self.file);
        let _ = fs::remove_dir(&self.directory);
    }
}

/// # Safety
/// Caller must uphold the trusted native code and filesystem contract.
unsafe fn open_library(path: &Path) -> Result<Library, Error> {
    #[cfg(target_os = "linux")]
    {
        use libloading::os::unix::{Library as UnixLibrary, RTLD_LOCAL, RTLD_NOW};
        // SAFETY: caller independently trusts this code and its dependencies.
        unsafe { UnixLibrary::open(Some(path), RTLD_NOW | RTLD_LOCAL) }
            .map(Into::into)
            .map_err(|_| Error::LoadFailed)
    }
    #[cfg(target_os = "windows")]
    {
        use libloading::os::windows::{
            Library as WindowsLibrary, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR,
            LOAD_LIBRARY_SEARCH_SYSTEM32,
        };
        // SAFETY: same trust contract; limit ordinary dependency lookup.
        unsafe {
            WindowsLibrary::load_with_flags(
                path,
                LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32,
            )
        }
        .map(Into::into)
        .map_err(|_| Error::LoadFailed)
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    {
        let _ = path;
        Err(Error::WrongTarget)
    }
}

/// # Safety
/// The named symbol must implement the exact function signature T.
unsafe fn symbol<T: Copy>(library: &Library, name: &'static str) -> Result<T, Error> {
    // SAFETY: signature is part of the trusted ABI; Module retains the library.
    unsafe { library.get::<T>(name.as_bytes()) }
        .map(|symbol| *symbol)
        .map_err(|_| Error::Symbol(name))
}

fn status(code: u32) -> Result<(), Error> {
    if code == 0 {
        Ok(())
    } else {
        Err(Error::PluginStatus(code))
    }
}

/// A trusted ABI-1 or ABI-2 library, owner-thread only, never on the hot path.
/// Instances borrow this module, so unloading cannot invalidate live handles.
pub struct Module {
    // Field order: unload the library before deleting its staged file.
    _library: Library,
    _stage: Stage,
    pin: Pin,
    manifest: Manifest,
    create: CreateFn,
    invoke: InvokeFn,
    destroy: DestroyFn,
    capture: Option<CaptureFn>,
    handles: RefCell<BTreeSet<u64>>,
    poisoned: Cell<bool>,
    _owner_thread: PhantomData<Rc<()>>,
}

impl Module {
    /// Explicit experimental load; no implicit discovery/activation.
    ///
    /// # Safety
    /// The caller must independently trust the binary and every dependency,
    /// including native initializers and destructors, and their adherence to
    /// the documented C ABI (no unwind, no out-of-bounds writes, no retained
    /// pointers, valid handles, no background execution after unload).
    /// The absolute staging root and its ancestors must be owner-controlled
    /// and protected from other writers for the entire module lifetime
    /// (including Windows ACLs). A content pin alone is not this guarantee.
    /// No in-process native code can be sandboxed by this API. Use only on
    /// a host worker; capture delivery uses the separate scoped runtime bridge.
    pub unsafe fn load(store: &Store, image: &ArtifactImage, root: &Path) -> Result<Self, Error> {
        if !store.is_approved(image.pin()) {
            return Err(Error::Unapproved);
        }
        if Target::current() != Some(image.pin().target()) {
            return Err(Error::WrongTarget);
        }
        let caps = image.manifest().capabilities();
        if !supported_capabilities(caps) {
            return Err(Error::UnsupportedCapabilities);
        }
        let stage = Stage::create(root, image)?;
        // SAFETY: caller provides the independent trust and private-root
        // guarantees; native initializers can already run here.
        let library = unsafe { open_library(&stage.file) }?;
        // SAFETY: ABI signatures are part of the caller's trust contract.
        let version: VersionFn = unsafe { symbol(&library, "cx_plugin_abi_version") }?;
        let actual = unsafe { version() };
        if !matches!(actual, COMMAND_ABI_VERSION | ABI_VERSION) {
            return Err(Error::AbiMismatch { actual });
        }
        if caps.receive_capture && actual != ABI_VERSION {
            return Err(Error::UnsupportedCapabilities);
        }
        let describe: DescribeFn = unsafe { symbol(&library, "cx_plugin_descriptor") }?;
        let create: CreateFn = unsafe { symbol(&library, "cx_plugin_create") }?;
        let invoke: InvokeFn = unsafe { symbol(&library, "cx_plugin_invoke") }?;
        let destroy: DestroyFn = unsafe { symbol(&library, "cx_plugin_destroy") }?;
        let capture = if caps.receive_capture {
            // SAFETY: ABI 2 declares this exact read-only callback signature.
            Some(unsafe { symbol::<CaptureFn>(&library, "cx_plugin_capture") }?)
        } else {
            None
        };
        let expected = descriptor(image.manifest());
        let mut reply = vec![0; expected.len()];
        let mut len = 0;
        // SAFETY: the buffers are valid for their advertised capacity.
        status(unsafe { describe(reply.as_mut_ptr(), reply.len() as u32, &mut len) })?;
        if len as usize != expected.len() || reply != expected {
            return Err(Error::DescriptorMismatch);
        }
        Ok(Self {
            _library: library,
            _stage: stage,
            pin: image.pin().clone(),
            manifest: image.manifest().clone(),
            create,
            invoke,
            destroy,
            capture,
            handles: RefCell::new(BTreeSet::new()),
            poisoned: Cell::new(false),
            _owner_thread: PhantomData,
        })
    }

    fn authorized(&self, store: &Store) -> Result<(), Error> {
        if self.poisoned.get() {
            return Err(Error::Poisoned);
        }
        if !store.is_approved(&self.pin) {
            return Err(Error::Unapproved);
        }
        Ok(())
    }

    /// Starts independent plugin-local state. No host capabilities are granted.
    pub fn open(&self, store: &Store) -> Result<Instance<'_>, Error> {
        self.authorized(store)?;
        if self.handles.borrow().len() >= MAX_INSTANCES {
            return Err(Error::InstanceLimit);
        }
        let mut handle = 0;
        // SAFETY: the trusted ABI writes one u64 to the valid out-pointer.
        status(unsafe { (self.create)(&mut handle) })?;
        if handle == 0 {
            self.poisoned.set(true);
            return Err(Error::InvalidHandle);
        }
        if !self.handles.borrow_mut().insert(handle) {
            // Do not destroy a duplicate: it could be another live instance.
            self.poisoned.set(true);
            return Err(Error::DuplicateHandle);
        }
        Ok(Instance {
            module: self,
            handle: Some(handle),
        })
    }
}

/// A native instance cannot outlive its module. Explicit close reports
/// shutdown failure; Drop is a best-effort cleanup backstop.
pub struct Instance<'module> {
    module: &'module Module,
    handle: Option<u64>,
}

impl Instance<'_> {
    /// Invoke only a declared, bounded action using caller-owned buffers.
    /// Revocation immediately denies subsequent opens and calls.
    pub fn invoke(
        &mut self,
        store: &Store,
        action: &str,
        request: &[u8],
        reply: &mut [u8],
    ) -> Result<usize, Error> {
        self.module.authorized(store)?;
        let descriptor = self
            .module
            .manifest
            .actions()
            .iter()
            .find(|candidate| candidate.id == action)
            .ok_or(Error::UnknownAction)?;
        if request.len() > descriptor.max_request_bytes {
            return Err(Error::RequestTooLarge);
        }
        if reply.len() < descriptor.max_reply_bytes {
            return Err(Error::ReplyBufferTooSmall);
        }
        let reply = &mut reply[..descriptor.max_reply_bytes];
        reply.fill(0);
        let handle = self.handle.ok_or(Error::InvalidHandle)?;
        let mut len = 0;
        // SAFETY: each pointer is valid for its advertised slice length.
        // The native trust contract forbids retention and writes past reply.
        let result = status(unsafe {
            (self.module.invoke)(
                handle,
                action.as_ptr(),
                action.len() as u32,
                request.as_ptr(),
                request.len() as u32,
                reply.as_mut_ptr(),
                reply.len() as u32,
                &mut len,
            )
        });
        if let Err(error) = result {
            reply.fill(0);
            return Err(error);
        }
        if len as usize > reply.len() {
            reply.fill(0);
            self.module.poisoned.set(true);
            return Err(Error::InvalidReplyLength);
        }
        Ok(len as usize)
    }

    /// Internal worker-only path; the Core host authorizes the source before
    /// building the chunk. The bytes are immutable and borrowed for the call.
    fn receive_chunk(&mut self, store: &Store, bytes: &[u8]) -> Result<(), Error> {
        self.module.authorized(store)?;
        let capture = self.module.capture.ok_or(Error::CaptureUnavailable)?;
        if bytes.len() > capture::MAX_CHUNK_BYTES {
            return Err(Error::CaptureTooLarge);
        }
        let handle = self.handle.ok_or(Error::InvalidHandle)?;
        // SAFETY: the trusted ABI receives only a valid read-only byte slice
        // for the duration of this call. It may not retain the pointer.
        status(unsafe { capture(handle, bytes.as_ptr(), bytes.len() as u32) })
    }

    fn destroy(&mut self) -> Result<(), Error> {
        if let Some(handle) = self.handle.take() {
            self.module.handles.borrow_mut().remove(&handle);
            // SAFETY: each successfully issued handle is destroyed at most
            // once while its library is still loaded. Revocation never
            // prevents teardown of existing state.
            let result = status(unsafe { (self.module.destroy)(handle) });
            if result.is_err() {
                self.module.poisoned.set(true);
            }
            result
        } else {
            Ok(())
        }
    }

    pub fn close(mut self) -> Result<(), Error> {
        self.destroy()
    }
}

impl Drop for Instance<'_> {
    fn drop(&mut self) {
        let _ = self.destroy();
    }
}

impl Drop for Module {
    fn drop(&mut self) {
        // A safe caller can forget an Instance. Fence all remaining handles
        // before unloading, even in that case.
        for handle in std::mem::take(self.handles.get_mut()) {
            // SAFETY: these are outstanding handles of this live library.
            let _ = unsafe { (self.destroy)(handle) };
        }
    }
}
