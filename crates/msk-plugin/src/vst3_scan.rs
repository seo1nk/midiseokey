//! VST3 module loading and inspection in the quarantine scanner.

use crate::{PluginDescriptor, PluginError};
use std::path::Path;

/// Loads a VST3 module and inspects an audio class using the native VST3 interfaces.
///
/// Run this only in the quarantine subprocess. Loading and probing a plugin executes its native
/// code and may crash or block. If a bundle exports multiple audio classes, pass its 32-digit
/// class ID (with an optional `vst3:` prefix) to select the class to inspect.
fn inspect_vst3_in_scanner(
    path: &Path,
    class_id: Option<&str>,
) -> Result<PluginDescriptor, PluginError> {
    validate_vst3_extension(path)?;

    #[cfg(any(target_os = "macos", target_os = "windows"))]
    {
        native::inspect(path, class_id)
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let _ = class_id;
        Err(PluginError::UnsupportedPlatform { format: "VST3" })
    }
}

fn validate_vst3_extension(path: &Path) -> Result<(), PluginError> {
    if !path
        .extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| extension.eq_ignore_ascii_case("vst3"))
    {
        return Err(PluginError::Vst3Scan(String::from("expected a .vst3 path")));
    }
    Ok(())
}

/// Emits the scanned descriptor as JSON from the quarantine subprocess.
///
/// This redirects the scanner's stdout to stderr before calling native code. The scanner keeps a
/// private copy of the original stdout handle for JSON so that vendor logging cannot corrupt it.
/// Invoke this only as the final operation of the scanner CLI.
pub fn write_vst3_scan_result(path: &Path, class_id: Option<&str>) -> Result<(), PluginError> {
    #[cfg(any(target_os = "macos", windows))]
    {
        use std::io::Write as _;

        let mut output = reserve_stdout_for_descriptor()?;
        let descriptor = inspect_vst3_in_scanner(path, class_id)?;
        serde_json::to_writer_pretty(&mut output, &descriptor)?;
        output.write_all(b"\n")?;
        Ok(())
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        inspect_vst3_in_scanner(path, class_id).map(|_| ())
    }
}

#[cfg(target_os = "macos")]
fn reserve_stdout_for_descriptor() -> std::io::Result<std::fs::File> {
    let output = rustix::io::fcntl_dupfd_cloexec(std::io::stdout(), 3)?;
    rustix::stdio::dup2_stdout(std::io::stderr())?;
    Ok(std::fs::File::from(output))
}

#[cfg(windows)]
#[expect(
    unsafe_code,
    reason = "scanner must redirect both Windows and C runtime stdout"
)]
fn reserve_stdout_for_descriptor() -> std::io::Result<std::fs::File> {
    use std::os::windows::io::{AsHandle, AsRawHandle};
    use windows_sys::Win32::System::Console::{STD_OUTPUT_HANDLE, SetStdHandle};

    let output = std::io::stdout().as_handle().try_clone_to_owned()?;
    // SAFETY: The scanner owns its C standard descriptors and the OS owns the stderr handle
    // for the life of the process. The separate duplicate above remains the JSON output.
    unsafe {
        if libc::dup2(2, 1) != 0
            || SetStdHandle(STD_OUTPUT_HANDLE, std::io::stderr().as_raw_handle()) == 0
        {
            return Err(std::io::Error::last_os_error());
        }
    }
    Ok(std::fs::File::from(output))
}

#[cfg(any(target_os = "macos", target_os = "windows"))]
#[expect(unsafe_code, reason = "VST3 is a native COM-style ABI")]
pub(crate) mod native {
    use crate::{
        PluginCategory, PluginDescriptor, PluginError, PluginFormat, path_mtime_unix_secs,
    };
    use std::cell::RefCell;
    use std::collections::BTreeMap;
    use std::ffi::{c_char, c_void};
    use std::path::{Path, PathBuf};
    use std::ptr;
    use std::rc::{Rc, Weak};
    use vst3::{Class, ComPtr, ComWrapper, Interface, Steinberg::Vst::*, Steinberg::*};

    const MAX_FACTORY_CLASSES: i32 = 4096;
    const MAX_AUDIO_BUSES: i32 = 256;
    type GetFactory = unsafe extern "system" fn() -> *mut IPluginFactory;
    type ScanResult<T> = Result<T, PluginError>;

    type ModuleHook = unsafe extern "system" fn() -> bool;

    thread_local! {
        // VST3 modules are loaded and released on the host UI thread. The cache keeps no
        // ownership, so the module stays loaded only while a scanner or processor uses it.
        static MODULES: RefCell<BTreeMap<PathBuf, Weak<LoadedModule>>> =
            const { RefCell::new(BTreeMap::new()) };
    }

    /// Keeps the native module loaded while its VST3 interfaces are in use.
    pub(crate) struct Module(Rc<LoadedModule>);

    impl Module {
        /// Loads a module on the UI thread, reusing an open handle for the same path.
        pub(crate) fn load(path: &Path) -> ScanResult<Self> {
            let path = path.canonicalize()?;
            if let Some(module) =
                MODULES.with(|modules| modules.borrow().get(&path).and_then(Weak::upgrade))
            {
                return Ok(Self(module));
            }

            // Native code runs outside the RefCell borrow.
            let module = Rc::new(LoadedModule::load(path)?);
            MODULES.with(|modules| {
                modules
                    .borrow_mut()
                    .insert(module.path.clone(), Rc::downgrade(&module));
            });
            Ok(Self(module))
        }

        /// Returns the module's factory, with one owned reference.
        ///
        /// # Safety
        ///
        /// Keep a module handle alive until the factory and all interfaces created from it are
        /// released. Call the factory and release the interfaces on the VST3 UI thread.
        pub(crate) unsafe fn factory(&self) -> ScanResult<ComPtr<IPluginFactory>> {
            // SAFETY: The export was resolved during loading and this handle keeps it live.
            unsafe { ComPtr::from_raw((self.0.get_factory)()) }
                .ok_or_else(|| scan_error("GetPluginFactory returned null"))
        }

        fn close(self) -> ScanResult<()> {
            if let Some(mut module) = Rc::into_inner(self.0) {
                module.exit()?;
            }
            Ok(())
        }
    }

    struct LoadedModule {
        path: PathBuf,
        get_factory: GetFactory,
        exit: Option<ModuleHook>,
        #[cfg(target_os = "macos")]
        bundle: core_foundation::bundle::CFBundle,
        #[cfg(windows)]
        _library: libloading::os::windows::Library,
    }

    impl LoadedModule {
        #[cfg(target_os = "macos")]
        fn load(path: PathBuf) -> ScanResult<Self> {
            use core_foundation::base::TCFType;
            use core_foundation::bundle::{
                CFBundle, CFBundleLoadExecutable, CFBundleRef, CFBundleUnloadExecutable,
            };
            use core_foundation::string::CFString;
            use core_foundation::url::CFURL;

            if !path.is_dir() || !path.join("Contents/Info.plist").is_file() {
                return Err(scan_error(
                    "expected a macOS VST3 bundle with Contents/Info.plist",
                ));
            }
            let url =
                CFURL::from_path(&path, true).ok_or_else(|| scan_error("invalid bundle URL"))?;
            let bundle =
                CFBundle::new(url).ok_or_else(|| scan_error("invalid Core Foundation bundle"))?;
            let bundle_ref = bundle.as_concrete_TypeRef();

            // SAFETY: The owned bundle stays alive through unloading, and each symbol is checked
            // before it is called with the documented module ABI.
            let (get_factory, exit) = unsafe {
                if CFBundleLoadExecutable(bundle_ref) == 0 {
                    return Err(scan_error(
                        "could not load the macOS VST3 bundle executable",
                    ));
                }
                let entry = bundle.function_pointer_for_name(CFString::new("bundleEntry"));
                let exit = bundle.function_pointer_for_name(CFString::new("bundleExit"));
                let factory = bundle.function_pointer_for_name(CFString::new("GetPluginFactory"));
                if entry.is_null() || exit.is_null() || factory.is_null() {
                    CFBundleUnloadExecutable(bundle_ref);
                    return Err(scan_error("missing required VST3 module exports"));
                }
                let entry: unsafe extern "C" fn(CFBundleRef) -> bool = std::mem::transmute(entry);
                if !entry(bundle_ref) {
                    CFBundleUnloadExecutable(bundle_ref);
                    return Err(scan_error("bundleEntry failed"));
                }
                let get_factory: GetFactory = std::mem::transmute(factory);
                let exit: ModuleHook = std::mem::transmute(exit);
                (get_factory, exit)
            };
            Ok(Self {
                path,
                get_factory,
                exit: Some(exit),
                bundle,
            })
        }

        #[cfg(windows)]
        fn load(path: PathBuf) -> ScanResult<Self> {
            use libloading::os::windows::{
                LOAD_LIBRARY_SEARCH_DEFAULT_DIRS, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR, Library,
            };

            #[cfg(target_arch = "x86_64")]
            const ARCH: &str = "x86_64-win";
            #[cfg(target_arch = "x86")]
            const ARCH: &str = "x86-win";
            #[cfg(target_arch = "aarch64")]
            const ARCH: &str = "arm64-win";

            let module_path = if path.is_dir() {
                let filename = path
                    .file_name()
                    .ok_or_else(|| scan_error("invalid bundle name"))?;
                path.join("Contents").join(ARCH).join(filename)
            } else {
                path.clone()
            };

            // SAFETY: The loaded library owns the code backing the documented VST3 exports.
            let (library, get_factory, exit) = unsafe {
                let library = Library::load_with_flags(
                    &module_path,
                    LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_DEFAULT_DIRS,
                )
                .map_err(|error| scan_error(format!("could not load VST3 module: {error}")))?;
                let get_factory = *library
                    .get::<GetFactory>(b"GetPluginFactory\0")
                    .map_err(|_| scan_error("missing GetPluginFactory export"))?;
                if let Ok(init) = library.get::<ModuleHook>(b"InitDll\0")
                    && !init()
                {
                    return Err(scan_error("InitDll failed"));
                }
                let exit = library
                    .get::<ModuleHook>(b"ExitDll\0")
                    .ok()
                    .map(|symbol| *symbol);
                (library, get_factory, exit)
            };
            Ok(Self {
                path,
                get_factory,
                exit,
                _library: library,
            })
        }

        fn exit(&mut self) -> ScanResult<()> {
            if let Some(exit) = self.exit.take() {
                // SAFETY: The library is loaded and this is the final module owner, after all
                // its VST3 objects have been released.
                if !unsafe { exit() } {
                    #[cfg(target_os = "macos")]
                    let hook = "bundleExit";
                    #[cfg(windows)]
                    let hook = "ExitDll";
                    return Err(scan_error(format!("{hook} failed")));
                }
            }
            Ok(())
        }
    }

    impl Drop for LoadedModule {
        fn drop(&mut self) {
            let _ = self.exit();
            #[cfg(target_os = "macos")]
            {
                use core_foundation::base::TCFType;
                use core_foundation::bundle::CFBundleUnloadExecutable;

                // SAFETY: The last module handle is gone and the module exit hook has run.
                unsafe { CFBundleUnloadExecutable(self.bundle.as_concrete_TypeRef()) };
            }
            let _ = MODULES.try_with(|modules| {
                let mut modules = modules.borrow_mut();
                if modules
                    .get(&self.path)
                    .is_some_and(|entry| entry.strong_count() == 0)
                {
                    modules.remove(&self.path);
                }
            });
        }
    }

    pub(super) fn inspect(path: &Path, selected: Option<&str>) -> ScanResult<PluginDescriptor> {
        let module = Module::load(path)?;
        #[cfg(target_os = "macos")]
        let descriptor = objc2::rc::autoreleasepool(|_| {
            let mtm = objc2::MainThreadMarker::new()
                .ok_or_else(|| scan_error("VST3 editor probing requires the main thread"))?;
            let app = objc2_app_kit::NSApplication::sharedApplication(mtm);
            app.setActivationPolicy(objc2_app_kit::NSApplicationActivationPolicy::Prohibited);

            // SAFETY: All factory and component references are released by inspect_factory.
            unsafe { inspect_factory(&module, selected) }
        });
        #[cfg(windows)]
        // SAFETY: All factory and component references are released by inspect_factory.
        let descriptor = unsafe { inspect_factory(&module, selected) };

        let exit = module.close();
        descriptor.and_then(|descriptor| exit.map(|()| descriptor))
    }

    unsafe fn inspect_factory(
        module: &Module,
        selected: Option<&str>,
    ) -> ScanResult<PluginDescriptor> {
        let path = &module.0.path;
        let host = ComWrapper::new(ScannerHost);
        let host_ref = host
            .as_com_ref::<IHostApplication>()
            .ok_or_else(|| scan_error("could not create the scanner host context"))?;
        let context = host_ref.upcast::<FUnknown>().as_ptr();

        // SAFETY: Both the module and host context outlive every interface created below.
        // The bindings manage reference counts. All output structs and IDs have the SDK ABI.
        unsafe {
            let factory = module.factory()?;
            let count = factory.countClasses();
            if !(1..=MAX_FACTORY_CLASSES).contains(&count) {
                return Err(scan_error(format!("invalid VST3 class count {count}")));
            }

            let factory2 = factory.cast::<IPluginFactory2>();
            let factory3 = factory.cast::<IPluginFactory3>();
            if let Some(factory3) = &factory3 {
                let _ = factory3.setHostContext(context);
            }
            let mut factory_info: PFactoryInfo = std::mem::zeroed();
            check(factory.getFactoryInfo(&mut factory_info), "getFactoryInfo")?;

            let mut classes = Vec::new();
            for index in 0..count {
                let mut class: PClassInfo = std::mem::zeroed();
                check(factory.getClassInfo(index, &mut class), "getClassInfo")?;
                if c_string(&class.category) == "Audio Module Class" {
                    if class.cid == [0; 16] {
                        return Err(scan_error("audio class ID is null"));
                    }
                    let uid = class_uid(class.cid);
                    if classes.iter().any(|(_, existing, _)| *existing == uid) {
                        return Err(scan_error(format!("duplicate audio class ID {uid}")));
                    }
                    classes.push((index, uid, class));
                }
            }

            let (index, uid, class) = if let Some(selected) = selected {
                let requested = selected.strip_prefix("vst3:").unwrap_or(selected);
                classes
                    .into_iter()
                    .find(|(_, uid, _)| uid[5..].eq_ignore_ascii_case(requested))
                    .ok_or_else(|| scan_error(format!("audio class {selected} was not found")))?
            } else if let [class] = classes.as_slice() {
                class.clone()
            } else if classes.is_empty() {
                return Err(scan_error("factory exports no VST3 audio classes"));
            } else {
                let ids: Vec<&str> = classes.iter().map(|(_, uid, _)| uid.as_str()).collect();
                return Err(scan_error(format!(
                    "bundle exports multiple VST3 audio classes; select one by class ID ({})",
                    ids.join(", "),
                )));
            };

            let mut info2: PClassInfo2 = std::mem::zeroed();
            let mut info_w: PClassInfoW = std::mem::zeroed();
            let has_unicode = factory3.as_ref().is_some_and(|factory| {
                factory.getClassInfoUnicode(index, &mut info_w) == kResultOk
                    && info_w.cid == class.cid
            });
            let has_info2 = !has_unicode
                && factory2.as_ref().is_some_and(|factory| {
                    factory.getClassInfo2(index, &mut info2) == kResultOk && info2.cid == class.cid
                });

            let (name, vendor, categories) = if has_unicode {
                (
                    utf16_string(&info_w.name),
                    utf16_string(&info_w.vendor),
                    c_string(&info_w.subCategories),
                )
            } else if has_info2 {
                (
                    c_string(&info2.name),
                    c_string(&info2.vendor),
                    c_string(&info2.subCategories),
                )
            } else {
                (c_string(&class.name), String::new(), String::new())
            };
            let name = if name.trim().is_empty() {
                c_string(&class.name)
            } else {
                name
            };
            if name.trim().is_empty() {
                return Err(scan_error(format!("audio class {uid} has no name")));
            }
            let vendor = if vendor.trim().is_empty() {
                c_string(&factory_info.vendor)
            } else {
                vendor
            };
            let category = match categories.split('|').next() {
                Some("Instrument") => PluginCategory::Instrument,
                Some("Fx") => PluginCategory::Effect,
                _ => {
                    return Err(scan_error(format!(
                        "audio class {uid} has no supported instrument/effect category"
                    )));
                }
            };

            let component = create_instance::<IComponent>(&factory, &class.cid)?;
            let _processor = component
                .cast::<IAudioProcessor>()
                .ok_or_else(|| scan_error("audio class does not implement IAudioProcessor"))?;
            let _component_lifecycle = initialize(component.clone().upcast(), context)?;
            let input_channels =
                audio_channels(&component, BusDirections_::kInput as BusDirection)?;
            let output_channels =
                audio_channels(&component, BusDirections_::kOutput as BusDirection)?;
            if output_channels == 0 {
                return Err(scan_error("audio class has no main audio output channels"));
            }
            let has_custom_ui = probe_editor(&factory, &component, context)?;

            Ok(PluginDescriptor {
                uid,
                name,
                vendor,
                format: PluginFormat::Vst3,
                category,
                bundle_path: Some(path.to_path_buf()),
                mtime_unix_secs: path_mtime_unix_secs(path),
                input_channels,
                output_channels,
                has_custom_ui,
                au_component: None,
            })
        }
    }

    /// Creates a class instance with an owned reference.
    ///
    /// # Safety
    ///
    /// The factory and its module must remain loaded for the call and the returned object.
    pub(crate) unsafe fn create_instance<I: Interface>(
        factory: &ComPtr<IPluginFactory>,
        cid: &TUID,
    ) -> ScanResult<ComPtr<I>> {
        let mut object = ptr::null_mut();
        // SAFETY: Both IDs are fixed-width SDK values and the factory writes the requested
        // interface's owned reference through the provided out pointer.
        unsafe {
            check(
                factory.createInstance(cid.as_ptr(), I::IID.as_ptr().cast(), &mut object),
                "createInstance",
            )?;
            ComPtr::from_raw(object.cast())
                .ok_or_else(|| scan_error("createInstance returned null"))
        }
    }

    /// Terminates an initialized plug-in object on drop.
    pub(crate) struct Initialized(ComPtr<IPluginBase>);

    impl Drop for Initialized {
        fn drop(&mut self) {
            // SAFETY: This guard exists only after successful initialization and owns a live reference.
            unsafe { self.0.terminate() };
        }
    }

    /// Initializes a plug-in object on the UI thread.
    ///
    /// # Safety
    ///
    /// The host context and module must outlive the guard, which must drop on the UI thread.
    pub(crate) unsafe fn initialize(
        plugin: ComPtr<IPluginBase>,
        context: *mut FUnknown,
    ) -> ScanResult<Initialized> {
        // SAFETY: The factory returned this interface and the context outlives the guard.
        check(unsafe { plugin.initialize(context) }, "initialize")?;
        Ok(Initialized(plugin))
    }

    fn audio_channels(component: &ComPtr<IComponent>, direction: BusDirection) -> ScanResult<u16> {
        let media = MediaTypes_::kAudio as MediaType;
        // SAFETY: The component is live and initialized. Each bus query writes an SDK BusInfo.
        unsafe {
            let count = component.getBusCount(media, direction);
            if !(0..=MAX_AUDIO_BUSES).contains(&count) {
                return Err(scan_error(format!("invalid audio bus count {count}")));
            }
            let mut channels = 0_u16;
            for index in 0..count {
                let mut bus: BusInfo = std::mem::zeroed();
                check(
                    component.getBusInfo(media, direction, index, &mut bus),
                    "getBusInfo",
                )?;
                let channel_count = u16::try_from(bus.channelCount)
                    .map_err(|_| scan_error("invalid audio bus channel count"))?;
                if bus.mediaType != media || bus.direction != direction {
                    return Err(scan_error(
                        "audio bus has an unexpected media type or direction",
                    ));
                }
                if bus.busType == BusTypes_::kMain as BusType {
                    channels = channels
                        .checked_add(channel_count)
                        .ok_or_else(|| scan_error("too many main audio channels"))?;
                } else if bus.busType != BusTypes_::kAux as BusType {
                    return Err(scan_error("invalid audio bus type"));
                }
            }
            Ok(channels)
        }
    }

    fn probe_editor(
        factory: &ComPtr<IPluginFactory>,
        component: &ComPtr<IComponent>,
        context: *mut FUnknown,
    ) -> ScanResult<bool> {
        #[cfg(target_os = "macos")]
        const NATIVE_VIEW: FIDString = kPlatformTypeNSView;
        #[cfg(windows)]
        const NATIVE_VIEW: FIDString = kPlatformTypeHWND;

        // SAFETY: The component is initialized and the controller and view are released before
        // returning. A combined component/controller uses its existing initialization.
        unsafe {
            let _lifecycle;
            let controller = if let Some(controller) = component.cast::<IEditController>() {
                controller
            } else {
                let mut id: TUID = [0; 16];
                match component.getControllerClassId(&mut id) {
                    result if result == kResultFalse || result == kNotImplemented => {
                        return Ok(false);
                    }
                    result => check(result, "getControllerClassId")?,
                }
                if id == [0; 16] {
                    return Err(scan_error("getControllerClassId returned a null class ID"));
                }
                let controller = create_instance::<IEditController>(factory, &id)?;
                _lifecycle = initialize(controller.clone().upcast(), context)?;
                controller
            };
            let view = ComPtr::from_raw(controller.createView(ViewType::kEditor));
            Ok(view.is_some_and(|view| view.isPlatformTypeSupported(NATIVE_VIEW) == kResultOk))
        }
    }

    pub(crate) fn class_uid(id: TUID) -> String {
        use std::fmt::Write as _;

        let bytes = id.map(|byte| byte as u8);
        #[cfg(windows)]
        let bytes = {
            let mut bytes = bytes;
            bytes[..4].reverse();
            bytes[4..6].reverse();
            bytes[6..8].reverse();
            bytes
        };
        let mut uid = String::with_capacity(37);
        uid.push_str("vst3:");
        for byte in bytes {
            let _ = write!(uid, "{byte:02x}");
        }
        uid
    }

    fn c_string(bytes: &[c_char]) -> String {
        String::from_utf8_lossy(
            &bytes
                .iter()
                .take_while(|&&byte| byte != 0)
                .map(|&byte| byte as u8)
                .collect::<Vec<_>>(),
        )
        .into_owned()
    }

    fn utf16_string(chars: &[u16]) -> String {
        String::from_utf16_lossy(chars.split(|&ch| ch == 0).next().unwrap_or_default())
    }

    pub(crate) fn check(result: tresult, operation: &str) -> ScanResult<()> {
        if result == kResultOk {
            Ok(())
        } else {
            Err(scan_error(format!(
                "{operation} failed with VST3 result {result}"
            )))
        }
    }

    fn scan_error(reason: impl Into<String>) -> PluginError {
        PluginError::Vst3Scan(reason.into())
    }

    pub(crate) struct ScannerHost;

    impl Class for ScannerHost {
        type Interfaces = (IHostApplication,);
    }

    impl IHostApplicationTrait for ScannerHost {
        unsafe fn getName(&self, name: *mut String128) -> tresult {
            if name.is_null() {
                return kInvalidArgument;
            }
            // SAFETY: The SDK requires callers to provide a writable 128-unit string buffer.
            let name = unsafe { &mut *name };
            name.fill(0);
            for (unit, byte) in name.iter_mut().zip("midiseokey".encode_utf16()) {
                *unit = byte;
            }
            kResultOk
        }

        unsafe fn createInstance(
            &self,
            _cid: *mut TUID,
            _iid: *mut TUID,
            object: *mut *mut c_void,
        ) -> tresult {
            if !object.is_null() {
                // SAFETY: This is the caller's SDK out parameter for the requested object.
                unsafe { *object = ptr::null_mut() };
            }
            kNoInterface
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_existing_file_with_a_non_vst3_extension() {
        let manifest = Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml");
        assert!(manifest.is_file());
        assert!(matches!(
            inspect_vst3_in_scanner(&manifest, None),
            Err(PluginError::Vst3Scan(_))
        ));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn rejects_bundle_with_macho_magic_and_no_loadable_module() -> Result<(), PluginError> {
        let directory = tempfile::tempdir()?;
        let bundle = directory.path().join("Fake.vst3");
        let contents = bundle.join("Contents");
        std::fs::create_dir_all(contents.join("MacOS"))?;
        std::fs::write(
            contents.join("Info.plist"),
            br#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
<key>CFBundleExecutable</key><string>Fake</string>
<key>CFBundlePackageType</key><string>BNDL</string>
</dict></plist>"#,
        )?;
        std::fs::write(
            contents.join("MacOS/Fake"),
            [0xcf, 0xfa, 0xed, 0xfe, 0, 0, 0, 0],
        )?;

        assert!(matches!(
            inspect_vst3_in_scanner(&bundle, None),
            Err(PluginError::Vst3Scan(_))
        ));
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn rejects_a_pe_header_without_a_loadable_module() -> Result<(), PluginError> {
        let directory = tempfile::tempdir()?;
        let module = directory.path().join("Fake.vst3");
        std::fs::write(&module, b"MZ\0\0")?;
        assert!(matches!(
            inspect_vst3_in_scanner(&module, None),
            Err(PluginError::Vst3Scan(_))
        ));
        Ok(())
    }
}
