//! Win32 applier for the side-effect-free [`shell_integration::JumpList`] model.
//!
//! This is the only module that talks to `ICustomDestinationList`. It builds
//! `IShellLinkW` items, commits them as user tasks and optionally appends the
//! Frequent/Recent destination categories. Every COM reference is released by
//! the `windows` smart pointers on drop; COM is uninitialized only when this
//! module initialized it. Nothing here starts a process or writes the registry.
//! Failures are reported, never panicked on ([`apply_best_effort`] logs and
//! returns `false`), so a broken jump list cannot stop the player from opening.

use std::fmt;
use std::path::Path;

use windows::core::{GUID, HRESULT, PCWSTR};
use windows::Win32::Foundation::{
    E_ACCESSDENIED, E_OUTOFMEMORY, RPC_E_CHANGED_MODE, S_FALSE, S_OK,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER,
    COINIT_APARTMENTTHREADED, COINIT_MULTITHREADED,
};
use windows::Win32::UI::Shell::Common::{IObjectArray, IObjectCollection};
use windows::Win32::UI::Shell::{ICustomDestinationList, IShellLinkW, KDC_FREQUENT, KDC_RECENT};

use crate::shell_integration::{self, AppIdentity, JumpList, JumpTask, ShellError, MAX_JUMP_TASKS};

const CLSID_DESTINATION_LIST: GUID = GUID::from_u128(0x77f10cf0_3db5_4966_b520_b7c54fd35ed6);
const CLSID_ENUMERABLE_OBJECT_COLLECTION: GUID =
    GUID::from_u128(0x2d3468c1_36a7_43b6_ac24_d3f02fd9607a);
const CLSID_SHELL_LINK: GUID = GUID::from_u128(0x00021401_0000_0000_c000_000000000046);
const MAX_APP_ID_BYTES: usize = 128;
/// `HRESULT_FROM_WIN32(ERROR_INSUFFICIENT_BUFFER)`, used by the shell when a
/// destination list cannot hold another item.
const INSUFFICIENT_BUFFER_HRESULT: HRESULT = HRESULT(0x8007_007A_u32 as i32);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApplyError {
    InvalidExecutable(String),
    InvalidAppId(String),
    InvalidTask {
        index: usize,
        cause: ShellError,
    },
    /// Too many tasks for a jump list (or the shell refused another item).
    ListFull,
    ComInit(i32),
    Denied(&'static str),
    Com {
        operation: &'static str,
        code: u32,
    },
}

impl fmt::Display for ApplyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidExecutable(path) => {
                write!(f, "invalid jump-list executable: {path}")
            }
            Self::InvalidAppId(id) => write!(f, "invalid AppUserModelID: {id}"),
            Self::InvalidTask { index, cause } => {
                write!(f, "jump task {index} is invalid: {cause}")
            }
            Self::ListFull => f.write_str("jump list is full"),
            Self::ComInit(code) => write!(f, "COM init failed with HRESULT 0x{code:08X}"),
            Self::Denied(operation) => write!(f, "{operation} was denied"),
            Self::Com { operation, code } => {
                write!(f, "{operation} failed with HRESULT 0x{code:08X}")
            }
        }
    }
}

impl std::error::Error for ApplyError {}

pub type Result<T> = std::result::Result<T, ApplyError>;

/// Known-category hooks are off by default: adding Frequent/Recent changes the
/// user's jump list layout without being asked.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ApplyOptions {
    pub known_categories: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApplyReport {
    pub tasks: usize,
    pub known_categories: usize,
    /// Minimum slot count reported by `BeginList`.
    pub min_slots: u32,
}

/// Pure, COM-free projection of a [`JumpTask`] onto shell-link fields.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkSpec {
    /// Executable written by `IShellLinkW::SetPath`.
    pub path: String,
    /// Quoted, already-separated arguments for `SetArguments`.
    pub arguments: String,
    /// Icon file for `SetIconLocation` (index 0).
    pub icon: String,
    /// Tooltip/title for `SetDescription`.
    pub description: String,
}

/// Join the task's argv into one command-line tail, quoting each argument.
/// Kept pure so the exact bytes handed to `SetArguments` can be tested.
pub fn quoted_arguments(task: &JumpTask) -> shell_integration::Result<String> {
    if task.argv.is_empty() || task.argv.len() > shell_integration::MAX_JUMP_ARGV {
        return Err(ShellError::TooManyArguments);
    }
    let mut tail = String::new();
    for (index, arg) in task.argv.iter().enumerate() {
        if index > 0 {
            tail.push(' ');
        }
        tail.push_str(&shell_integration::quote_arg(arg)?);
    }
    if tail.len() > shell_integration::MAX_JUMP_ARG_BYTES {
        return Err(ShellError::Oversized);
    }
    Ok(tail)
}

/// Validate and project one task. The model's `JumpList::push` already checks
/// most bounds; rechecking here also covers tasks built by hand.
pub fn link_spec(
    task: &JumpTask,
    executable: &str,
    default_icon: &str,
) -> shell_integration::Result<LinkSpec> {
    if task.display.is_empty() || task.display.len() > shell_integration::MAX_JUMP_DISPLAY_BYTES {
        return Err(ShellError::Oversized);
    }
    let icon = task.icon.as_deref().unwrap_or(default_icon);
    shell_integration::quote_arg(icon)?;
    Ok(LinkSpec {
        path: executable.to_owned(),
        arguments: quoted_arguments(task)?,
        icon: icon.to_owned(),
        description: task.display.clone(),
    })
}

fn validate_executable(executable: &Path) -> Result<String> {
    AppIdentity::new(executable)
        .map(|app| app.executable)
        .map_err(|_| ApplyError::InvalidExecutable(executable.display().to_string()))
}

fn validate_app_id(app_id: &str) -> Result<()> {
    if app_id.is_empty()
        || app_id.trim() != app_id
        || app_id.len() > MAX_APP_ID_BYTES
        || app_id.chars().any(char::is_control)
        || app_id.contains('\0')
    {
        return Err(ApplyError::InvalidAppId(app_id.to_owned()));
    }
    Ok(())
}

fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(std::iter::once(0)).collect()
}

fn com_error(operation: &'static str, code: HRESULT) -> ApplyError {
    if code == E_ACCESSDENIED {
        ApplyError::Denied(operation)
    } else if code == E_OUTOFMEMORY || code == INSUFFICIENT_BUFFER_HRESULT {
        ApplyError::ListFull
    } else {
        ApplyError::Com {
            operation,
            code: code.0 as u32,
        }
    }
}

/// RAII COM apartment. Only a successful *first* `CoInitializeEx` needs a
/// matching `CoUninitialize`; `S_FALSE` means somebody else owns this thread.
struct ComApartment {
    owns: bool,
}

impl ComApartment {
    fn init() -> Result<Self> {
        let code = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        if code == S_OK {
            return Ok(Self { owns: true });
        }
        if code == S_FALSE {
            return Ok(Self { owns: false });
        }
        if code == RPC_E_CHANGED_MODE {
            // The thread is already MTA. Shell COM objects prefer STA, but a
            // functioning MTA apartment is still better than failing outright.
            let code = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
            if code.is_ok() {
                return Ok(Self { owns: code == S_OK });
            }
            return Err(ApplyError::ComInit(code.0));
        }
        Err(ApplyError::ComInit(code.0))
    }
}

impl Drop for ComApartment {
    fn drop(&mut self) {
        if self.owns {
            unsafe { CoUninitialize() };
        }
    }
}

fn set_link(link: &IShellLinkW, spec: &LinkSpec) -> Result<()> {
    let path = wide(&spec.path);
    let arguments = wide(&spec.arguments);
    let icon = wide(&spec.icon);
    let description = wide(&spec.description);
    unsafe {
        link.SetPath(PCWSTR(path.as_ptr()))
            .map_err(|err| com_error("SetPath", err.code()))?;
        link.SetArguments(PCWSTR(arguments.as_ptr()))
            .map_err(|err| com_error("SetArguments", err.code()))?;
        link.SetIconLocation(PCWSTR(icon.as_ptr()), 0)
            .map_err(|err| com_error("SetIconLocation", err.code()))?;
        link.SetDescription(PCWSTR(description.as_ptr()))
            .map_err(|err| com_error("SetDescription", err.code()))?;
    }
    Ok(())
}

unsafe fn apply_com(
    app_id: &str,
    specs: &[LinkSpec],
    options: ApplyOptions,
) -> Result<ApplyReport> {
    unsafe {
        let destination: ICustomDestinationList =
            CoCreateInstance(&CLSID_DESTINATION_LIST, None, CLSCTX_INPROC_SERVER)
                .map_err(|err| com_error("CoCreateInstance(DestinationList)", err.code()))?;
        let app_id = wide(app_id);
        destination
            .SetAppID(PCWSTR(app_id.as_ptr()))
            .map_err(|err| com_error("SetAppID", err.code()))?;

        let mut min_slots = 0u32;
        let _removed: IObjectArray = destination
            .BeginList(&mut min_slots)
            .map_err(|err| com_error("BeginList", err.code()))?;

        let mut categories = 0usize;
        if options.known_categories {
            destination
                .AppendKnownCategory(KDC_FREQUENT)
                .map_err(|err| com_error("AppendKnownCategory(Frequent)", err.code()))?;
            destination
                .AppendKnownCategory(KDC_RECENT)
                .map_err(|err| com_error("AppendKnownCategory(Recent)", err.code()))?;
            categories = 2;
        }

        if !specs.is_empty() {
            let collection: IObjectCollection = CoCreateInstance(
                &CLSID_ENUMERABLE_OBJECT_COLLECTION,
                None,
                CLSCTX_INPROC_SERVER,
            )
            .map_err(|err| com_error("CoCreateInstance(ObjectCollection)", err.code()))?;
            for spec in specs {
                let link: IShellLinkW =
                    CoCreateInstance(&CLSID_SHELL_LINK, None, CLSCTX_INPROC_SERVER)
                        .map_err(|err| com_error("CoCreateInstance(ShellLink)", err.code()))?;
                set_link(&link, spec)?;
                collection
                    .AddObject(&link)
                    .map_err(|err| com_error("AddObject", err.code()))?;
            }
            destination
                .AddUserTasks(&collection)
                .map_err(|err| com_error("AddUserTasks", err.code()))?;
        }

        destination
            .CommitList()
            .map_err(|err| com_error("CommitList", err.code()))?;
        Ok(ApplyReport {
            tasks: specs.len(),
            known_categories: categories,
            min_slots,
        })
    }
}

/// Validate everything, then commit the whole list in one COM transaction.
/// No process is launched and no registry key is touched.
pub fn apply(
    executable: &Path,
    app_id: &str,
    list: &JumpList,
    options: ApplyOptions,
) -> Result<ApplyReport> {
    let executable = validate_executable(executable)?;
    validate_app_id(app_id)?;
    let specs = list
        .tasks()
        .iter()
        .enumerate()
        .map(|(index, task)| {
            link_spec(task, &executable, &executable)
                .map_err(|cause| ApplyError::InvalidTask { index, cause })
        })
        .collect::<std::result::Result<Vec<_>, _>>()?;
    if specs.len() > MAX_JUMP_TASKS {
        return Err(ApplyError::ListFull);
    }
    let _com = ComApartment::init()?;
    unsafe { apply_com(app_id, &specs, options) }
}

/// Fail-open entry point: logs the error and returns `false` instead of
/// propagating a COM failure into startup/UI code.
pub fn apply_best_effort(
    executable: &Path,
    app_id: &str,
    list: &JumpList,
    options: ApplyOptions,
) -> bool {
    match apply(executable, app_id, list, options) {
        Ok(_) => true,
        Err(err) => {
            crate::diag::warn(format_args!("jump list not applied: {err}"));
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn quoted_arguments_quote_each_separated_argument() {
        let file = JumpTask::open_file(r"C:\Media\A & B\clip.mkv").unwrap();
        assert_eq!(
            quoted_arguments(&file).unwrap(),
            r#""C:\Media\A & B\clip.mkv""#
        );

        let mut multi = JumpTask::open_file(r"C:\Media\clip.mkv").unwrap();
        multi.argv.push("https://example.test/v.mp4".into());
        assert_eq!(
            quoted_arguments(&multi).unwrap(),
            r#""C:\Media\clip.mkv" "https://example.test/v.mp4""#
        );
    }

    #[test]
    fn quoted_arguments_reject_empty_too_many_and_oversized() {
        let mut task = JumpTask::open_file("C:\\Media\\clip.mkv").unwrap();
        task.argv.clear();
        assert_eq!(quoted_arguments(&task), Err(ShellError::TooManyArguments));

        task.argv = vec!["x".to_owned(); shell_integration::MAX_JUMP_ARGV + 1];
        assert_eq!(quoted_arguments(&task), Err(ShellError::TooManyArguments));

        task.argv = vec!["x".repeat(shell_integration::MAX_JUMP_ARG_BYTES + 1)];
        assert_eq!(quoted_arguments(&task), Err(ShellError::Oversized));

        task.argv = vec!["say \"hi\".mkv".to_owned()];
        assert_eq!(quoted_arguments(&task), Err(ShellError::QuoteInArgument));
    }

    #[test]
    fn link_spec_uses_executable_default_icon_and_display() {
        let task = JumpTask::resume_last(r"C:\Media\clip.mkv")
            .unwrap()
            .with_icon(r"C:\Icons\nova.ico");
        let spec = link_spec(&task, r"C:\Program Files\Nova\nova.exe", "fallback.ico").unwrap();
        assert_eq!(spec.path, r"C:\Program Files\Nova\nova.exe");
        assert_eq!(spec.arguments, r#""C:\Media\clip.mkv""#);
        assert_eq!(spec.icon, r"C:\Icons\nova.ico");
        assert_eq!(spec.description, "Resume clip.mkv");

        let plain = JumpTask::open_file("C:\\Media\\clip.mkv").unwrap();
        let spec = link_spec(&plain, "C:\\nova.exe", "C:\\nova.exe").unwrap();
        assert_eq!(spec.icon, "C:\\nova.exe");
    }

    #[test]
    fn link_spec_rejects_oversized_display() {
        let mut task = JumpTask::open_file("C:\\Media\\clip.mkv").unwrap();
        task.display = "x".repeat(shell_integration::MAX_JUMP_DISPLAY_BYTES + 1);
        assert_eq!(
            link_spec(&task, "C:\\nova.exe", "C:\\nova.exe"),
            Err(ShellError::Oversized)
        );
    }

    #[test]
    fn apply_validates_before_initializing_com() {
        let exe = PathBuf::from(r"C:\Program Files\Nova\nova.exe");
        let mut list = JumpList::new();
        list.push(JumpTask::open_file("C:\\Media\\clip.mkv").unwrap())
            .unwrap();

        assert!(matches!(
            apply(
                Path::new("nova.exe"),
                "NovaPlayer.Nova.0.2",
                &list,
                ApplyOptions::default()
            ),
            Err(ApplyError::InvalidExecutable(_))
        ));
        assert!(matches!(
            apply(&exe, "", &list, ApplyOptions::default()),
            Err(ApplyError::InvalidAppId(_))
        ));
        assert!(matches!(
            apply(&exe, " NovaPlayer.Nova.0.2", &list, ApplyOptions::default()),
            Err(ApplyError::InvalidAppId(_))
        ));
    }

    #[test]
    #[ignore = "manual: writes the current user's Windows jump list"]
    fn live_apply_writes_jump_list() {
        let exe = std::env::current_exe().unwrap();
        let mut list = JumpList::new();
        list.push(JumpTask::open_url("https://example.test/v.mp4").unwrap())
            .unwrap();
        let report = apply(
            &exe,
            shell_integration::APP_USER_MODEL_ID,
            &list,
            ApplyOptions::default(),
        )
        .unwrap();
        assert_eq!(report.tasks, 1);
        assert_eq!(report.known_categories, 0);
    }
}
