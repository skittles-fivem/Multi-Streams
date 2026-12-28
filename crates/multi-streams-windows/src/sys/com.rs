//! COM: the taskbar, the Recycle Bin, shortcuts and Explorer.

use std::ffi::c_void;
use std::io;
use std::marker::PhantomData;
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::{Arc, Mutex, PoisonError};

use windows::Win32::Foundation::{E_ABORT, HWND, PROPERTYKEY};
use windows::Win32::Storage::EnhancedStorage::PKEY_AppUserModel_ID;
use windows::Win32::System::Com::StructuredStorage::{PROPVARIANT, PropVariantToStringAlloc};
use windows::Win32::System::Com::{
    CLSCTX_ALL, CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE,
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, IPersistFile, STGM_READ,
};
use windows::Win32::UI::Shell::PropertiesSystem::IPropertyStore;
use windows::Win32::UI::Shell::{
    FOF_ALLOWUNDO, FOF_NO_CONNECTED_ELEMENTS, FOF_NO_UI, FOFX_EARLYFAILURE, FOFX_RECYCLEONDELETE,
    FOLDERID_Programs, FileOperation, IFileOperation, IFileOperationProgressSink,
    IFileOperationProgressSink_Impl, IShellItem, IShellLinkW, ITaskbarList3, KF_FLAG_DEFAULT,
    SHCreateItemFromParsingName, SHGetKnownFolderPath, SHOpenFolderAndSelectItems,
    SHParseDisplayName, SIGDN_FILESYSPATH, SetCurrentProcessExplicitAppUserModelID, ShellLink,
    TBPF_INDETERMINATE, TBPF_NOPROGRESS, TBPF_NORMAL, TBPF_PAUSED, TSF_DELETE_RECYCLE_IF_POSSIBLE,
    TaskbarList,
};
use windows::core::{HRESULT, Interface, PCWSTR, PWSTR, Ref, Result, implement};
use windows_sys::Win32::Foundation::{ERROR_CANCELLED, ERROR_NO_ASSOCIATION};
use windows_sys::Win32::System::Threading::INFINITE;
use windows_sys::Win32::UI::Shell::{
    SEE_MASK_FLAG_NO_UI, SEE_MASK_NOASYNC, SHCNE_ASSOCCHANGED, SHCNF_IDLIST, SHChangeNotify,
    SHELLEXECUTEINFOW, ShellExecuteExW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, MSG, MWMO_INPUTAVAILABLE, MsgWaitForMultipleObjectsEx, PM_REMOVE,
    PeekMessageW, QS_ALLINPUT, SW_SHOWNORMAL,
};

use super::{Signal, wide};
use multi_streams_types::taskbar::TaskbarProgress;

/// COM on this thread, as a single-threaded apartment: what the shell's objects ask for.
pub struct Apartment(PhantomData<*const ()>);

impl Apartment {
    pub fn enter() -> Result<Self> {
        // SAFETY: no pointers. Each success is matched by one CoUninitialize, on the same thread,
        // as an `Apartment` can't leave it.
        unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE).ok()? };
        Ok(Self(PhantomData))
    }
}

impl Drop for Apartment {
    fn drop(&mut self) {
        // SAFETY: see `enter`. The objects made meanwhile are gone: whoever made them holds the
        // apartment for longer.
        unsafe { CoUninitialize() };
    }
}

/// Waits for the signal, and meanwhile hands on this thread's window messages, as an apartment has
/// to. It may return early: ask again.
pub fn wait(signal: &Signal) {
    let handle = signal.0.as_raw_handle();
    // SAFETY: one handle, open while `signal` is.
    unsafe {
        MsgWaitForMultipleObjectsEx(1, &handle, INFINITE, QS_ALLINPUT, MWMO_INPUTAVAILABLE);
    }
    let mut message = MSG::default();
    // SAFETY: `message` is ours to write to, and dispatched only as Windows filled it in.
    unsafe {
        while PeekMessageW(&mut message, ptr::null_mut(), 0, 0, PM_REMOVE) != 0 {
            DispatchMessageW(&message);
        }
    }
}

/// Names the app to the taskbar and the notifications, for this process.
pub fn name_process(id: &str) -> Result<()> {
    let id = wide(id)?;
    // SAFETY: a string of ours.
    unsafe { SetCurrentProcessExplicitAppUserModelID(PCWSTR(id.as_ptr())) }
}

pub struct Taskbar(ITaskbarList3);

impl Taskbar {
    pub fn new() -> Result<Self> {
        // SAFETY: the class makes this interface. HrInit has to be, and is, the first call.
        unsafe {
            let list: ITaskbarList3 = CoCreateInstance(&TaskbarList, None, CLSCTX_INPROC_SERVER)?;
            list.HrInit()?;
            Ok(Self(list))
        }
    }

    /// `window` may be closed already: Windows then answers with an error.
    pub fn show(&self, window: isize, progress: TaskbarProgress) -> Result<()> {
        const WHOLE: u64 = 10_000;
        let window = HWND(window as *mut c_void);
        let (state, part) = match progress {
            TaskbarProgress::None => (TBPF_NOPROGRESS, None),
            TaskbarProgress::Indeterminate => (TBPF_INDETERMINATE, None),
            TaskbarProgress::Normal(part) => (TBPF_NORMAL, Some(part)),
            TaskbarProgress::Paused(part) => (TBPF_PAUSED, Some(part)),
        };
        // SAFETY: a window handle is only a number to look up. No other pointers.
        unsafe {
            self.0.SetProgressState(window, state)?;
            if let Some(part) = part {
                // A cast keeps to the ends, and makes 0 of what is no number.
                let done = (part.clamp(0.0, 1.0) * WHOLE as f64) as u64;
                self.0.SetProgressValue(window, done, WHOLE)?;
            }
        }
        Ok(())
    }
}

/// How recycling some files went.
#[derive(Debug, Default)]
pub struct Recycled {
    /// Where they are now, in the Recycle Bin.
    pub moved_to: Vec<PathBuf>,
    /// The first file that has no Recycle Bin to go to. It was left alone.
    pub no_bin: Option<PathBuf>,
    /// The first other failure.
    pub failed: Option<HRESULT>,
}

/// Hears of each file before and after, and stops what would be a deletion for good.
#[implement(IFileOperationProgressSink)]
struct Watcher(Arc<Mutex<Recycled>>);

impl Watcher {
    fn note(&self, change: impl FnOnce(&mut Recycled)) {
        change(&mut self.0.lock().unwrap_or_else(PoisonError::into_inner));
    }
}

fn path_of(item: &IShellItem) -> Result<PathBuf> {
    // SAFETY: the item is alive. The text is ours to free, which `taken` does.
    unsafe {
        Ok(PathBuf::from(taken(
            item.GetDisplayName(SIGDN_FILESYSPATH)?,
        )))
    }
}

/// Copies a string Windows made for us, and frees it.
///
/// # Safety
///
/// `text` ends in a zero, comes from the COM allocator, and isn't used again.
unsafe fn taken(text: PWSTR) -> String {
    // SAFETY: as promised above.
    unsafe {
        let copy = String::from_utf16_lossy(text.as_wide());
        CoTaskMemFree(Some(text.as_ptr() as *const c_void));
        copy
    }
}

#[allow(non_snake_case, reason = "the names are COM's")]
impl IFileOperationProgressSink_Impl for Watcher_Impl {
    /// The flag says that this file is about to be moved to the Recycle Bin. Without it, the file
    /// would be deleted for good.
    fn PreDeleteItem(&self, flags: u32, item: Ref<IShellItem>) -> Result<()> {
        if flags & TSF_DELETE_RECYCLE_IF_POSSIBLE.0 as u32 != 0 {
            return Ok(());
        }
        let path = item.ok().and_then(path_of).unwrap_or_default();
        self.note(|so_far| {
            so_far.no_bin.get_or_insert(path);
        });
        Err(E_ABORT.into())
    }

    fn PostDeleteItem(
        &self,
        _: u32,
        _: Ref<IShellItem>,
        result: HRESULT,
        now: Ref<IShellItem>,
    ) -> Result<()> {
        self.note(|so_far| {
            if result.is_err() {
                so_far.failed.get_or_insert(result);
            } else if let Some(path) = now.as_ref().and_then(|item| path_of(item).ok()) {
                so_far.moved_to.push(path);
            }
        });
        Ok(())
    }

    fn StartOperations(&self) -> Result<()> {
        Ok(())
    }
    fn FinishOperations(&self, _: HRESULT) -> Result<()> {
        Ok(())
    }
    fn PreRenameItem(&self, _: u32, _: Ref<IShellItem>, _: &PCWSTR) -> Result<()> {
        Ok(())
    }
    fn PostRenameItem(
        &self,
        _: u32,
        _: Ref<IShellItem>,
        _: &PCWSTR,
        _: HRESULT,
        _: Ref<IShellItem>,
    ) -> Result<()> {
        Ok(())
    }
    fn PreMoveItem(
        &self,
        _: u32,
        _: Ref<IShellItem>,
        _: Ref<IShellItem>,
        _: &PCWSTR,
    ) -> Result<()> {
        Ok(())
    }
    fn PostMoveItem(
        &self,
        _: u32,
        _: Ref<IShellItem>,
        _: Ref<IShellItem>,
        _: &PCWSTR,
        _: HRESULT,
        _: Ref<IShellItem>,
    ) -> Result<()> {
        Ok(())
    }
    fn PreCopyItem(
        &self,
        _: u32,
        _: Ref<IShellItem>,
        _: Ref<IShellItem>,
        _: &PCWSTR,
    ) -> Result<()> {
        Ok(())
    }
    fn PostCopyItem(
        &self,
        _: u32,
        _: Ref<IShellItem>,
        _: Ref<IShellItem>,
        _: &PCWSTR,
        _: HRESULT,
        _: Ref<IShellItem>,
    ) -> Result<()> {
        Ok(())
    }
    fn PreNewItem(&self, _: u32, _: Ref<IShellItem>, _: &PCWSTR) -> Result<()> {
        Ok(())
    }
    fn PostNewItem(
        &self,
        _: u32,
        _: Ref<IShellItem>,
        _: &PCWSTR,
        _: &PCWSTR,
        _: u32,
        _: HRESULT,
        _: Ref<IShellItem>,
    ) -> Result<()> {
        Ok(())
    }
    fn UpdateProgress(&self, _: u32, _: u32) -> Result<()> {
        Ok(())
    }
    fn ResetTimer(&self) -> Result<()> {
        Ok(())
    }
    fn PauseTimer(&self) -> Result<()> {
        Ok(())
    }
    fn ResumeTimer(&self) -> Result<()> {
        Ok(())
    }
}

/// Moves files to the Recycle Bin, without a window and without asking. The paths are whole ones,
/// written plainly. It needs an [`Apartment`], and lasts as long as it lasts.
pub fn recycle(files: &[PathBuf]) -> Result<Recycled> {
    let outcome = Arc::new(Mutex::new(Recycled::default()));
    let watcher: IFileOperationProgressSink = Watcher(outcome.clone()).into();
    // SAFETY: the class makes this interface. The strings are ours, and the operation, the items
    // and the watcher are counted references, held to the end.
    let result = unsafe {
        let operation: IFileOperation = CoCreateInstance(&FileOperation, None, CLSCTX_ALL)?;
        operation.SetOperationFlags(
            // Never the "page_files" folder Explorer ties to a saved "page.html".
            FOF_NO_UI
                | FOF_ALLOWUNDO
                | FOF_NO_CONNECTED_ELEMENTS
                | FOFX_RECYCLEONDELETE
                | FOFX_EARLYFAILURE,
        )?;
        for file in files {
            let path = wide(file)?;
            let item: IShellItem = SHCreateItemFromParsingName(PCWSTR(path.as_ptr()), None)?;
            operation.DeleteItem(&item, &watcher)?;
        }
        operation.PerformOperations()
    };
    let mut outcome = std::mem::take(&mut *outcome.lock().unwrap_or_else(PoisonError::into_inner));
    if let Err(error) = result {
        outcome.failed.get_or_insert(error.code());
    }
    Ok(outcome)
}

/// Opens the folder something is in, with it selected. It needs an [`Apartment`].
pub fn reveal(path: &Path) -> Result<()> {
    let path = wide(path)?;
    let mut list = ptr::null_mut();
    // SAFETY: a string of ours. The list is made by the first call and freed by us after the last
    // use; without a second list, the second call selects what the first one names.
    unsafe {
        SHParseDisplayName(PCWSTR(path.as_ptr()), None, &mut list, 0, None)?;
        let result = SHOpenFolderAndSelectItems(list, None, 0);
        CoTaskMemFree(Some(list as *const c_void));
        result
    }
}

/// Opens a file, folder or link as a double-click would, and shows no error of its own. A user who
/// answers no to a question of Windows' has had their way: that is no error. It needs an
/// [`Apartment`].
pub fn open(target: &Path, folder: Option<&Path>) -> io::Result<()> {
    match execute(None, target, folder) {
        // Asks the user which app to use.
        Err(error) if is(&error, ERROR_NO_ASSOCIATION) => execute(Some("openas"), target, folder),
        other => other,
    }
    .or_else(|error| {
        if is(&error, ERROR_CANCELLED) {
            return Ok(());
        }
        Err(error)
    })
}

fn is(error: &io::Error, code: u32) -> bool {
    error.raw_os_error() == Some(code as i32)
}

fn execute(verb: Option<&str>, target: &Path, folder: Option<&Path>) -> io::Result<()> {
    let target = wide(target)?;
    let verb = verb.map(wide).transpose()?;
    let folder = folder.map(wide).transpose()?;
    let text = |text: &Option<Vec<u16>>| text.as_ref().map_or(ptr::null(), |text| text.as_ptr());
    let mut info = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        // This thread ends right after: it has to be done by then.
        fMask: SEE_MASK_NOASYNC | SEE_MASK_FLAG_NO_UI,
        lpVerb: text(&verb),
        lpFile: target.as_ptr(),
        lpDirectory: text(&folder),
        nShow: SW_SHOWNORMAL,
        ..Default::default()
    };
    // SAFETY: strings of ours or null, and the size is right. No mask asks for another field.
    super::succeeded(unsafe { ShellExecuteExW(&mut info) })
}

/// The user's own part of the Start menu.
pub fn start_menu() -> Result<PathBuf> {
    // SAFETY: a constant, and a text that is ours to free, which `taken` does.
    unsafe {
        let path = SHGetKnownFolderPath(&FOLDERID_Programs, KF_FLAG_DEFAULT, None)?;
        Ok(PathBuf::from(taken(path)))
    }
}

const APP_ID: PROPERTYKEY = PKEY_AppUserModel_ID;

/// Writes a shortcut that carries the app's id, over one that is there. It needs an [`Apartment`].
pub fn write_shortcut(at: &Path, program: &Path, app_id: &str) -> Result<()> {
    let (at, target) = (wide(at)?, wide(program)?);
    let folder = wide(program.parent().unwrap_or(Path::new("")))?;
    // SAFETY: the class makes these interfaces, and the strings are ours.
    unsafe {
        let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
        link.SetPath(PCWSTR(target.as_ptr()))?;
        link.SetWorkingDirectory(PCWSTR(folder.as_ptr()))?;
        let store: IPropertyStore = link.cast()?;
        store.SetValue(&APP_ID, &PROPVARIANT::from(app_id))?;
        store.Commit()?;
        link.cast::<IPersistFile>()?.Save(PCWSTR(at.as_ptr()), true)
    }
}

/// The app id a shortcut carries: empty when it has none. It needs an [`Apartment`].
pub fn shortcut_app_id(at: &Path) -> Result<String> {
    let at = wide(at)?;
    // SAFETY: as above. The text is ours to free, which `taken` does.
    unsafe {
        let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
        link.cast::<IPersistFile>()?
            .Load(PCWSTR(at.as_ptr()), STGM_READ)?;
        let value = link.cast::<IPropertyStore>()?.GetValue(&APP_ID)?;
        if value.is_empty() {
            return Ok(String::new());
        }
        Ok(taken(PropVariantToStringAlloc(&value)?))
    }
}

/// Tells Explorer that the apps for links have changed.
pub fn links_changed() {
    // SAFETY: this event takes no items.
    unsafe {
        SHChangeNotify(
            SHCNE_ASSOCCHANGED as _,
            SHCNF_IDLIST as _,
            ptr::null(),
            ptr::null(),
        )
    };
}
