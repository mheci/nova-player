//! UI-free applier for [`shell_integration::RegistryPlan`].
//!
//! The model in `shell_integration` is side-effect free: this module is the
//! only slice that opens registry keys, and it never opens anything but HKCU.
//! It validates the whole plan before touching the registry, reads the current
//! state of just the planned keys, applies operations in a stable order and
//! keeps an in-memory rollback journal. Dry runs stop after validation and
//! planning; no key is created, written or deleted. Nothing here starts a
//! process: callers get command-line *strings* via [`helper_command_line`].
//!
//! Windows protects real defaults with a per-user `UserChoice` hash. Any key
//! path containing that segment, and any non-HKCU path, is rejected outright.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use windows::core::{w, PCWSTR, PWSTR};
use windows::Win32::Foundation::{
    ERROR_ACCESS_DENIED, ERROR_FILE_NOT_FOUND, ERROR_MORE_DATA, ERROR_NO_MORE_ITEMS,
    ERROR_PATH_NOT_FOUND, ERROR_SUCCESS, WIN32_ERROR,
};
use windows::Win32::System::Registry::{
    RegCloseKey, RegCreateKeyExW, RegDeleteTreeW, RegDeleteValueW, RegEnumValueW, RegOpenKeyExW,
    RegQueryValueExW, RegSetValueExW, HKEY, HKEY_CURRENT_USER, KEY_READ, KEY_WRITE,
    REG_CREATED_NEW_KEY, REG_DWORD, REG_OPTION_NON_VOLATILE, REG_SZ, REG_VALUE_TYPE,
};

use crate::shell_integration::{
    self, extension_assoc, MediaKind, RegistryDiff, RegistryKind, RegistryPlan, RegistryState,
    RegistryValue, RegistryValueRef,
};

const HKCU: &str = r"HKEY_CURRENT_USER\";
const NOVA_APPS: &str = r"Software\NovaPlayer\";
const NOVA_PROGID: &str = r"Software\Classes\NovaPlayer.";
const NOVA_PROTOCOL: &str = r"Software\Classes\nova";
const OPEN_WITH_PROGIDS: &str = r"\OpenWithProgids";
const FILE_ASSOCIATIONS: &str =
    r"HKEY_CURRENT_USER\Software\NovaPlayer\Capabilities\FileAssociations";
const REGISTERED_APPLICATIONS: &str = r"HKEY_CURRENT_USER\Software\RegisteredApplications";
const LEGACY_PROG_IDS: [&str; 2] = ["NovaPlayer.Video", "NovaPlayer.Audio"];
const MAX_VALUE_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApplyError {
    /// The plan named a hive other than HKCU.
    OutsideHkcu(String),
    /// The plan named a protected `UserChoice` key.
    UserChoice(String),
    InvalidKey(String),
    InvalidValue {
        key: String,
        name: String,
    },
    InvalidExecutable(String),
    /// A key that should have existed was absent.
    KeyNotFound(String),
    AccessDenied(String),
    UnsupportedValueType {
        key: String,
        name: String,
        kind: u32,
    },
    InvalidData {
        key: String,
        name: String,
    },
    Win32 {
        operation: &'static str,
        key: String,
        code: u32,
    },
    /// Mutations stopped and the in-memory journal was replayed. `failures`
    /// lists rollback steps that could not be restored.
    RolledBack {
        cause: Box<ApplyError>,
        failures: Vec<ApplyError>,
    },
}

impl fmt::Display for ApplyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::OutsideHkcu(key) => write!(f, "only HKCU may be modified: {key}"),
            Self::UserChoice(key) => write!(f, "UserChoice is protected: {key}"),
            Self::InvalidKey(key) => write!(f, "invalid registry key: {key}"),
            Self::InvalidValue { key, name } => {
                write!(f, "invalid value {name:?} on {key}")
            }
            Self::InvalidExecutable(exe) => write!(f, "invalid executable: {exe}"),
            Self::KeyNotFound(key) => write!(f, "registry key not found: {key}"),
            Self::AccessDenied(key) => write!(f, "access denied on registry key: {key}"),
            Self::UnsupportedValueType { key, name, kind } => {
                write!(f, "unsupported kind {kind} on {key} value {name:?}")
            }
            Self::InvalidData { key, name } => {
                write!(f, "unreadable data on {key} value {name:?}")
            }
            Self::Win32 {
                operation,
                key,
                code,
            } => write!(f, "{operation} failed on {key} with Win32 error {code}"),
            Self::RolledBack { cause, failures } => {
                write!(
                    f,
                    "rolled back after {cause} ({failures:?} restore failures)"
                )
            }
        }
    }
}

impl std::error::Error for ApplyError {}

pub type Result<T> = std::result::Result<T, ApplyError>;

/// Set `dry_run` to validate and diff without writing anything.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ApplyOptions {
    pub dry_run: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApplyReport {
    pub dry_run: bool,
    /// Mutations successfully performed (or planned, for a dry run).
    pub operations: usize,
    /// Journal entries recorded. Always zero for a dry run.
    pub journal: usize,
    pub diff: RegistryDiff,
}

/// Command-line modes offered to a host that wants to invoke this applier.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApplyAction {
    Apply,
    Revert,
    DryRun,
}

impl ApplyAction {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Apply => "apply",
            Self::Revert => "revert",
            Self::DryRun => "dry-run",
        }
    }
}

/// Build a quoted command line for a helper mode. No process is started.
pub fn helper_command_line(executable: &str, action: ApplyAction) -> Result<String> {
    let args: &[&str] = match action {
        ApplyAction::Apply => &["--associations", "apply"],
        ApplyAction::Revert => &["--associations", "revert"],
        ApplyAction::DryRun => &["--associations", "apply", "--dry-run"],
    };
    shell_integration::format_command_line(executable, args)
        .map_err(|_| ApplyError::InvalidExecutable(executable.to_owned()))
}

fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(std::iter::once(0)).collect()
}

fn wide_bytes(value: &str) -> Vec<u8> {
    wide(value)
        .into_iter()
        .flat_map(|unit| unit.to_le_bytes())
        .collect()
}

fn win32_error(operation: &'static str, key: &str, code: WIN32_ERROR) -> ApplyError {
    if code == ERROR_ACCESS_DENIED {
        ApplyError::AccessDenied(key.to_owned())
    } else if code == ERROR_FILE_NOT_FOUND || code == ERROR_PATH_NOT_FOUND {
        ApplyError::KeyNotFound(key.to_owned())
    } else {
        ApplyError::Win32 {
            operation,
            key: key.to_owned(),
            code: code.0,
        }
    }
}

fn validate_key(key: &str) -> Result<()> {
    if !key.starts_with(HKCU) {
        return Err(ApplyError::OutsideHkcu(key.to_owned()));
    }
    let subkey = &key[HKCU.len()..];
    if subkey.is_empty()
        || subkey
            .split('\\')
            .any(|p| p.is_empty() || p == "." || p == "..")
    {
        return Err(ApplyError::InvalidKey(key.to_owned()));
    }
    if key
        .split('\\')
        .any(|part| part.eq_ignore_ascii_case("UserChoice"))
    {
        return Err(ApplyError::UserChoice(key.to_owned()));
    }
    Ok(())
}

fn invalid_value(value: &RegistryValue) -> ApplyError {
    ApplyError::InvalidValue {
        key: value.key.clone(),
        name: value.name.clone(),
    }
}

fn validate_value(value: &RegistryValue) -> Result<()> {
    validate_key(&value.key)?;
    if value.name.contains('\0')
        || value.value.contains('\0')
        || value.value.len() > MAX_VALUE_BYTES
    {
        return Err(invalid_value(value));
    }
    match value.kind {
        RegistryKind::Sz => {}
        RegistryKind::Dword => {
            value
                .value
                .parse::<u32>()
                .map_err(|_| invalid_value(value))?;
        }
    }
    Ok(())
}

/// Validate every value in the plan before any registry call. Conflicting
/// definitions of one value are rejected so application order stays stable.
pub fn validate_plan(plan: &RegistryPlan) -> Result<()> {
    let mut seen = BTreeMap::new();
    for value in &plan.values {
        validate_value(value)?;
        if let Some(previous) = seen.insert(value.reference(), value) {
            if previous != value {
                return Err(invalid_value(value));
            }
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Scope {
    NovaOwned,
    Shared,
}

fn scope(key: &str) -> Scope {
    let Some(subkey) = key.strip_prefix(HKCU) else {
        return Scope::Shared;
    };
    if subkey == NOVA_APPS.trim_end_matches('\\')
        || subkey.starts_with(NOVA_APPS)
        || subkey.starts_with(NOVA_PROGID)
    {
        return Scope::NovaOwned;
    }
    if let Some(tail) = subkey.strip_prefix(NOVA_PROTOCOL) {
        if tail.is_empty() || tail.starts_with('\\') {
            return Scope::NovaOwned;
        }
    }
    Scope::Shared
}

/// Mirrors the ownership rule in `shell_integration`: whole keys are ours only
/// under Nova paths; shared keys are touched by our value names alone.
fn is_nova_value(reference: &RegistryValueRef) -> bool {
    if scope(&reference.key) == Scope::NovaOwned {
        return true;
    }
    (reference.key.contains(OPEN_WITH_PROGIDS) && reference.name.starts_with("NovaPlayer."))
        || (reference.key == REGISTERED_APPLICATIONS && reference.name == "NovaPlayer")
}

/// Always HKCU. `prefix` lets sandbox tests redirect writes under
/// `Software\NovaPlayerTest\<unique>` without changing the API used in prod.
#[derive(Debug, Clone, Copy)]
struct RegistryRoot<'a> {
    prefix: &'a str,
}

const HKCU_ROOT: RegistryRoot<'static> = RegistryRoot { prefix: "" };

fn mapped(root: &RegistryRoot<'_>, key: &str) -> String {
    let subkey = key.strip_prefix(HKCU).unwrap_or(key);
    if root.prefix.is_empty() {
        subkey.to_owned()
    } else {
        format!("{}\\{}", root.prefix, subkey)
    }
}

struct OwnedKey(HKEY);

impl Drop for OwnedKey {
    fn drop(&mut self) {
        unsafe {
            let _ = RegCloseKey(self.0);
        }
    }
}

fn open_key(
    root: &RegistryRoot<'_>,
    key: &str,
    access: windows::Win32::System::Registry::REG_SAM_FLAGS,
) -> Result<OwnedKey> {
    let path = wide(&mapped(root, key));
    let mut handle = HKEY::default();
    let code = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(path.as_ptr()),
            None,
            access,
            &mut handle,
        )
    };
    if code != ERROR_SUCCESS {
        return Err(win32_error("open", key, code));
    }
    Ok(OwnedKey(handle))
}

fn create_key(
    root: &RegistryRoot<'_>,
    key: &str,
) -> Result<windows::Win32::System::Registry::REG_CREATE_KEY_DISPOSITION> {
    let path = wide(&mapped(root, key));
    let mut handle = HKEY::default();
    let mut disposition = Default::default();
    let code = unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(path.as_ptr()),
            None,
            w!(""),
            REG_OPTION_NON_VOLATILE,
            KEY_READ | KEY_WRITE,
            None,
            &mut handle,
            Some(&mut disposition),
        )
    };
    if code != ERROR_SUCCESS {
        return Err(win32_error("create", key, code));
    }
    drop(OwnedKey(handle));
    Ok(disposition)
}

fn set_bytes(
    root: &RegistryRoot<'_>,
    key: &str,
    name: &str,
    kind: u32,
    bytes: &[u8],
) -> Result<()> {
    let handle = open_key(root, key, KEY_WRITE)?;
    let name = wide(name);
    // Validation guarantees an Sz/Dword here; raw restore only replays what we
    // read from the same registry.
    let kind = REG_VALUE_TYPE(kind);
    let code = unsafe { RegSetValueExW(handle.0, PCWSTR(name.as_ptr()), None, kind, Some(bytes)) };
    if code != ERROR_SUCCESS {
        return Err(win32_error("set", key, code));
    }
    Ok(())
}

fn delete_value(root: &RegistryRoot<'_>, reference: &RegistryValueRef) -> Result<()> {
    let handle = match open_key(root, &reference.key, KEY_WRITE) {
        Ok(handle) => handle,
        Err(ApplyError::KeyNotFound(_)) => return Ok(()),
        Err(error) => return Err(error),
    };
    let name = wide(&reference.name);
    let code = unsafe { RegDeleteValueW(handle.0, PCWSTR(name.as_ptr())) };
    if code != ERROR_SUCCESS && code != ERROR_FILE_NOT_FOUND {
        return Err(win32_error("delete value", &reference.key, code));
    }
    Ok(())
}

fn delete_tree(root: &RegistryRoot<'_>, key: &str) -> Result<()> {
    // The only destructive primitive in this module: never call it on a
    // shared key, even if a caller hands us one.
    if scope(key) != Scope::NovaOwned {
        return Err(ApplyError::InvalidKey(key.to_owned()));
    }
    let path = wide(&mapped(root, key));
    let code = unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, PCWSTR(path.as_ptr())) };
    if code != ERROR_SUCCESS && code != ERROR_FILE_NOT_FOUND {
        return Err(win32_error("delete tree", key, code));
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RawValue {
    kind: u32,
    bytes: Vec<u8>,
}

#[derive(Debug, Default)]
struct Snapshot {
    state: RegistryState,
    keys: BTreeSet<String>,
    raw: BTreeMap<RegistryValueRef, RawValue>,
}

fn decode(reference: &RegistryValueRef, raw: &RawValue) -> Result<Option<RegistryValue>> {
    let invalid = || ApplyError::InvalidData {
        key: reference.key.clone(),
        name: reference.name.clone(),
    };
    let value = if raw.kind == REG_SZ.0 {
        if !raw.bytes.len().is_multiple_of(2) {
            return Err(invalid());
        }
        let units: Vec<u16> = raw
            .bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| u16::from_le_bytes(*pair))
            .collect();
        let end = units
            .iter()
            .position(|&unit| unit == 0)
            .unwrap_or(units.len());
        String::from_utf16(&units[..end]).map_err(|_| invalid())?
    } else if raw.kind == REG_DWORD.0 {
        if raw.bytes.len() < 4 {
            return Err(invalid());
        }
        u32::from_le_bytes(raw.bytes[..4].try_into().expect("four bytes")).to_string()
    } else {
        return Ok(None);
    };
    let kind = if raw.kind == REG_DWORD.0 {
        RegistryKind::Dword
    } else {
        RegistryKind::Sz
    };
    Ok(Some(RegistryValue {
        key: reference.key.clone(),
        name: reference.name.clone(),
        value,
        kind,
    }))
}

fn query_value(handle: &OwnedKey, key: &str, name: &str) -> Result<Vec<u8>> {
    let wide_name = wide(name);
    let mut size = 0u32;
    let code = unsafe {
        RegQueryValueExW(
            handle.0,
            PCWSTR(wide_name.as_ptr()),
            None,
            None,
            None,
            Some(&mut size),
        )
    };
    if code != ERROR_SUCCESS {
        return Err(win32_error("query", key, code));
    }
    let mut bytes = vec![0u8; size as usize];
    let code = unsafe {
        RegQueryValueExW(
            handle.0,
            PCWSTR(wide_name.as_ptr()),
            None,
            None,
            Some(bytes.as_mut_ptr()),
            Some(&mut size),
        )
    };
    if code != ERROR_SUCCESS {
        return Err(win32_error("query", key, code));
    }
    bytes.truncate(size as usize);
    Ok(bytes)
}

fn enumerate_key(snapshot: &mut Snapshot, root: &RegistryRoot<'_>, key: &str) -> Result<()> {
    let handle = match open_key(root, key, KEY_READ) {
        Ok(handle) => handle,
        Err(ApplyError::KeyNotFound(_)) => return Ok(()),
        Err(error) => return Err(error),
    };
    snapshot.keys.insert(key.to_owned());
    let mut index = 0u32;
    loop {
        let mut buffer = vec![0u16; 128];
        let mut length = buffer.len() as u32;
        let mut kind = 0u32;
        let code = unsafe {
            RegEnumValueW(
                handle.0,
                index,
                Some(PWSTR(buffer.as_mut_ptr())),
                &mut length,
                None,
                Some(&mut kind),
                None,
                None,
            )
        };
        if code == ERROR_NO_MORE_ITEMS {
            break;
        }
        if code == ERROR_MORE_DATA {
            buffer.resize(length as usize + 64, 0);
            continue;
        }
        if code != ERROR_SUCCESS {
            return Err(win32_error("enumerate", key, code));
        }
        let name = String::from_utf16_lossy(&buffer[..length as usize]);
        let bytes = query_value(&handle, key, &name)?;
        snapshot.raw.insert(
            RegistryValueRef {
                key: key.to_owned(),
                name,
            },
            RawValue { kind, bytes },
        );
        index += 1;
    }
    Ok(())
}

/// Read only the values under keys the plan names. A missing key is an absent
/// (empty) state; access denied and other failures are typed errors.
fn read_snapshot(plan: &RegistryPlan, root: &RegistryRoot<'_>) -> Result<Snapshot> {
    let keys: BTreeSet<String> = plan.values.iter().map(|value| value.key.clone()).collect();
    let mut snapshot = Snapshot::default();
    for key in keys {
        enumerate_key(&mut snapshot, root, &key)?;
    }
    for (reference, raw) in &snapshot.raw {
        if let Some(value) = decode(reference, raw)? {
            snapshot.state.insert(reference.clone(), value);
        }
    }
    for value in &plan.values {
        if let Some(raw) = snapshot.raw.get(&value.reference()) {
            if !snapshot.state.contains_key(&value.reference()) {
                return Err(ApplyError::UnsupportedValueType {
                    key: value.key.clone(),
                    name: value.name.clone(),
                    kind: raw.kind,
                });
            }
        }
    }
    Ok(snapshot)
}

/// Public read-only view used for diffs and migration detection.
pub fn read_state(plan: &RegistryPlan) -> Result<RegistryState> {
    Ok(read_snapshot(plan, &HKCU_ROOT)?.state)
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Operation {
    CreateKey { key: String },
    SetValue { value: RegistryValue },
    DeleteValue { reference: RegistryValueRef },
    DeleteTree { key: String },
}

fn plan_apply(plan: &RegistryPlan, snapshot: &Snapshot) -> Vec<Operation> {
    let diff = plan.diff(&snapshot.state);
    let mut keys = BTreeSet::new();
    for value in diff.set.iter().chain(&diff.remove) {
        keys.insert(value.key.clone());
    }
    let mut operations = Vec::new();
    for key in keys {
        if !snapshot.keys.contains(&key) {
            operations.push(Operation::CreateKey { key });
        }
    }
    for value in diff.set {
        operations.push(Operation::SetValue { value });
    }
    for value in diff.remove {
        let reference = value.reference();
        if is_nova_value(&reference) {
            operations.push(Operation::DeleteValue { reference });
        }
    }
    operations
}

fn plan_revert(_plan: &RegistryPlan, snapshot: &Snapshot) -> Vec<Operation> {
    let mut operations = Vec::new();
    for reference in snapshot.state.keys() {
        if is_nova_value(reference) {
            operations.push(Operation::DeleteValue {
                reference: reference.clone(),
            });
        }
    }
    // Deepest keys first so a parent tree is removed only after its children.
    let mut keys: Vec<String> = snapshot
        .keys
        .iter()
        .filter(|key| scope(key) == Scope::NovaOwned)
        .cloned()
        .collect();
    keys.sort_by(|left, right| right.len().cmp(&left.len()).then_with(|| left.cmp(right)));
    for key in keys {
        operations.push(Operation::DeleteTree { key });
    }
    operations
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum JournalEntry {
    CreatedKey {
        key: String,
    },
    WroteValue {
        reference: RegistryValueRef,
        previous: Option<RawValue>,
    },
    DeletedValue {
        reference: RegistryValueRef,
        previous: RawValue,
    },
    DeletedTree {
        key: String,
        values: Vec<(RegistryValueRef, RawValue)>,
    },
}

fn set_raw(root: &RegistryRoot<'_>, reference: &RegistryValueRef, raw: &RawValue) -> Result<()> {
    set_bytes(root, &reference.key, &reference.name, raw.kind, &raw.bytes)
}

fn rollback(journal: &[JournalEntry], root: &RegistryRoot<'_>) -> Vec<ApplyError> {
    let mut failures = Vec::new();
    for entry in journal.iter().rev() {
        match entry {
            JournalEntry::CreatedKey { key } => {
                // shortcut: a shared key we had to create stays empty on
                // rollback; deleting it could race with another app's values.
                if scope(key) == Scope::NovaOwned {
                    if let Err(error) = delete_tree(root, key) {
                        failures.push(error);
                    }
                }
            }
            JournalEntry::WroteValue {
                reference,
                previous,
            } => {
                let result = match previous {
                    Some(raw) => set_raw(root, reference, raw),
                    None => delete_value(root, reference),
                };
                if let Err(error) = result {
                    failures.push(error);
                }
            }
            JournalEntry::DeletedValue {
                reference,
                previous,
            } => {
                if let Err(error) = set_raw(root, reference, previous) {
                    failures.push(error);
                }
            }
            JournalEntry::DeletedTree { key, values } => {
                let result = create_key(root, key).map(|_| ()).and_then(|()| {
                    for (reference, raw) in values {
                        set_raw(root, reference, raw)?;
                    }
                    Ok(())
                });
                if let Err(error) = result {
                    failures.push(error);
                }
            }
        }
    }
    failures
}

fn execute(
    plan: &RegistryPlan,
    snapshot: &Snapshot,
    operations: Vec<Operation>,
    root: &RegistryRoot<'_>,
) -> Result<ApplyReport> {
    let mut journal = Vec::new();
    let mut completed = 0usize;
    let outcome = (|| -> Result<()> {
        for operation in operations {
            match operation {
                Operation::CreateKey { key } => {
                    if create_key(root, &key)? == REG_CREATED_NEW_KEY {
                        journal.push(JournalEntry::CreatedKey { key: key.clone() });
                    }
                }
                Operation::SetValue { value } => {
                    let reference = value.reference();
                    let previous = snapshot.raw.get(&reference).cloned();
                    let (kind, bytes) = value_bytes(&value)?;
                    set_bytes(root, &value.key, &value.name, kind, &bytes)?;
                    journal.push(JournalEntry::WroteValue {
                        reference,
                        previous,
                    });
                }
                Operation::DeleteValue { reference } => {
                    let previous = snapshot
                        .raw
                        .get(&reference)
                        .cloned()
                        .ok_or_else(|| ApplyError::KeyNotFound(reference.name.clone()))?;
                    delete_value(root, &reference)?;
                    journal.push(JournalEntry::DeletedValue {
                        reference,
                        previous,
                    });
                }
                Operation::DeleteTree { key } => {
                    let prefix = format!("{key}\\");
                    let values = snapshot
                        .raw
                        .iter()
                        .filter(|(reference, _)| {
                            reference.key == key || reference.key.starts_with(&prefix)
                        })
                        .map(|(reference, raw)| (reference.clone(), raw.clone()))
                        .collect();
                    delete_tree(root, &key)?;
                    journal.push(JournalEntry::DeletedTree { key, values });
                }
            }
            completed += 1;
        }
        Ok(())
    })();
    if let Err(cause) = outcome {
        let failures = rollback(&journal, root);
        return Err(ApplyError::RolledBack {
            cause: Box::new(cause),
            failures,
        });
    }
    Ok(ApplyReport {
        dry_run: false,
        operations: completed,
        journal: journal.len(),
        diff: plan.diff(&snapshot.state),
    })
}

fn value_bytes(value: &RegistryValue) -> Result<(u32, Vec<u8>)> {
    match value.kind {
        RegistryKind::Sz => Ok((REG_SZ.0, wide_bytes(&value.value))),
        RegistryKind::Dword => {
            let number = value
                .value
                .parse::<u32>()
                .map_err(|_| invalid_value(value))?;
            Ok((REG_DWORD.0, number.to_le_bytes().to_vec()))
        }
    }
}

fn run(
    plan: &RegistryPlan,
    options: &ApplyOptions,
    root: &RegistryRoot<'_>,
) -> Result<ApplyReport> {
    validate_plan(plan)?;
    let snapshot = read_snapshot(plan, root)?;
    let operations = plan_apply(plan, &snapshot);
    let diff = plan.diff(&snapshot.state);
    if options.dry_run {
        return Ok(ApplyReport {
            dry_run: true,
            operations: operations.len(),
            journal: 0,
            diff,
        });
    }
    execute(plan, &snapshot, operations, root)
}

/// Validate and apply the plan to HKCU. Errors roll the journal back.
pub fn apply(plan: &RegistryPlan, options: &ApplyOptions) -> Result<ApplyReport> {
    run(plan, options, &HKCU_ROOT)
}

/// Validate and undo every value the plan owns, then remove emptied Nova keys.
pub fn revert(plan: &RegistryPlan, options: &ApplyOptions) -> Result<ApplyReport> {
    revert_inner(plan, &HKCU_ROOT, options.dry_run)
}

fn revert_inner(
    plan: &RegistryPlan,
    root: &RegistryRoot<'_>,
    dry_run: bool,
) -> Result<ApplyReport> {
    validate_plan(plan)?;
    let snapshot = read_snapshot(plan, root)?;
    let operations = plan_revert(plan, &snapshot);
    let diff = plan.diff(&snapshot.state);
    if dry_run {
        return Ok(ApplyReport {
            dry_run: true,
            operations: operations.len(),
            journal: 0,
            diff,
        });
    }
    execute(plan, &snapshot, operations, root)
}

/// Validation and diff only; never writes.
pub fn preview(plan: &RegistryPlan) -> Result<ApplyReport> {
    apply(plan, &ApplyOptions { dry_run: true })
}

/// Detect installer-era playlist entries registered under the video/audio
/// ProgIDs and describe the one-time move to `NovaPlayer.Playlist`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MigrationPlan {
    pub set: Vec<RegistryValue>,
    pub remove: Vec<RegistryValueRef>,
}

impl MigrationPlan {
    pub fn is_empty(&self) -> bool {
        self.set.is_empty() && self.remove.is_empty()
    }
}

fn is_playlist_extension(extension: &str) -> bool {
    extension_assoc(extension).is_some_and(|assoc| assoc.kind == MediaKind::Playlist)
}

fn desired_playlist(value: &RegistryValue) -> bool {
    if value.kind != RegistryKind::Sz {
        return false;
    }
    if value.key == FILE_ASSOCIATIONS {
        return value.name.starts_with('.') && value.value == MediaKind::Playlist.prog_id();
    }
    value.key.ends_with(OPEN_WITH_PROGIDS)
        && value.name == MediaKind::Playlist.prog_id()
        && value.value.is_empty()
}

fn legacy_playlist(reference: &RegistryValueRef, current: &RegistryValue) -> bool {
    if current.kind != RegistryKind::Sz {
        return false;
    }
    if let Some(base) = reference.key.strip_suffix(OPEN_WITH_PROGIDS) {
        let extension = base.rsplit('\\').next().unwrap_or("");
        return LEGACY_PROG_IDS.contains(&reference.name.as_str())
            && is_playlist_extension(extension.trim_start_matches('.'));
    }
    if reference.key == FILE_ASSOCIATIONS {
        return LEGACY_PROG_IDS.contains(&current.value.as_str())
            && is_playlist_extension(reference.name.trim_start_matches('.'));
    }
    false
}

/// The registration that replaces a legacy entry: `OpenWithProgids` keys use
/// the ProgID as the value *name*, capabilities use it as the data.
fn replacement_ref(reference: &RegistryValueRef) -> Option<RegistryValueRef> {
    if reference.key.ends_with(OPEN_WITH_PROGIDS) {
        Some(RegistryValueRef {
            key: reference.key.clone(),
            name: MediaKind::Playlist.prog_id().to_owned(),
        })
    } else if reference.key == FILE_ASSOCIATIONS {
        Some(reference.clone())
    } else {
        None
    }
}

/// Compare a snapshot of current values with the desired plan. Only playlist
/// entries are migrated: video/audio registrations stay on their ProgIDs, and
/// each playlist extension gets exactly one `NovaPlayer.Playlist` entry.
pub fn migration_plan(state: &RegistryState, desired: &RegistryPlan) -> MigrationPlan {
    let desired_refs: BTreeSet<RegistryValueRef> = desired
        .values
        .iter()
        .filter(|value| desired_playlist(value))
        .map(RegistryValue::reference)
        .collect();
    let mut migration = MigrationPlan::default();
    for value in &desired.values {
        if !desired_playlist(value) {
            continue;
        }
        let reference = value.reference();
        if state.get(&reference) != Some(value) {
            migration.set.push(value.clone());
        }
    }
    for (reference, current) in state {
        if legacy_playlist(reference, current)
            && replacement_ref(reference)
                .is_some_and(|replacement| desired_refs.contains(&replacement))
        {
            migration.remove.push(reference.clone());
        }
    }
    migration
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shell_integration::AppIdentity;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn sz(key: &str, name: &str, value: &str) -> RegistryValue {
        RegistryValue {
            key: key.to_owned(),
            name: name.to_owned(),
            value: value.to_owned(),
            kind: RegistryKind::Sz,
        }
    }

    fn dword(key: &str, name: &str, value: &str) -> RegistryValue {
        RegistryValue {
            kind: RegistryKind::Dword,
            ..sz(key, name, value)
        }
    }

    fn plan(values: Vec<RegistryValue>) -> RegistryPlan {
        let mut values = values;
        values.sort();
        values.dedup();
        RegistryPlan { values }
    }

    fn snapshot(values: Vec<RegistryValue>, keys: &[&str]) -> Snapshot {
        let mut snap = Snapshot::default();
        for value in values {
            let reference = value.reference();
            let (kind, bytes) = value_bytes(&value).unwrap();
            snap.raw.insert(reference.clone(), RawValue { kind, bytes });
            snap.state.insert(reference, value);
        }
        snap.keys = keys.iter().map(|key| (*key).to_owned()).collect();
        snap
    }

    #[test]
    fn validation_rejects_unsafe_keys_and_values() {
        let valid = sz(
            r"HKEY_CURRENT_USER\Software\Classes\.mp4",
            "PerceivedType",
            "video",
        );
        assert_eq!(validate_plan(&plan(vec![valid.clone()])), Ok(()));
        let bad_key = sz(r"HKEY_LOCAL_MACHINE\Software\NovaPlayer", "x", "y");
        assert_eq!(
            validate_plan(&plan(vec![bad_key])),
            Err(ApplyError::OutsideHkcu(
                r"HKEY_LOCAL_MACHINE\Software\NovaPlayer".into()
            ))
        );
        let protected = sz(
            r"HKEY_CURRENT_USER\Software\Classes\.mp4\UserChoice",
            "ProgId",
            "OtherPlayer",
        );
        assert!(matches!(
            validate_plan(&plan(vec![protected])),
            Err(ApplyError::UserChoice(_))
        ));
        let malformed = sz(r"HKEY_CURRENT_USER\Software\\Nova", "x", "y");
        assert!(matches!(
            validate_plan(&plan(vec![malformed])),
            Err(ApplyError::InvalidKey(_))
        ));
        let bad_dword = dword(r"HKEY_CURRENT_USER\Software\NovaPlayer", "Version", "abc");
        assert!(matches!(
            validate_plan(&plan(vec![bad_dword])),
            Err(ApplyError::InvalidValue { .. })
        ));
        let embedded_nul = sz(r"HKEY_CURRENT_USER\Software\NovaPlayer", "Name", "a\0b");
        assert!(matches!(
            validate_plan(&plan(vec![embedded_nul])),
            Err(ApplyError::InvalidValue { .. })
        ));
        let conflict = sz(r"HKEY_CURRENT_USER\Software\NovaPlayer", "Name", "b");
        assert!(matches!(
            validate_plan(&plan(vec![
                sz(r"HKEY_CURRENT_USER\Software\NovaPlayer", "Name", "a"),
                conflict,
            ])),
            Err(ApplyError::InvalidValue { .. })
        ));
    }

    #[test]
    fn ownership_never_targets_shared_keys() {
        let nova = r"HKEY_CURRENT_USER\Software\NovaPlayer\Capabilities";
        let progid = r"HKEY_CURRENT_USER\Software\Classes\NovaPlayer.Video";
        let protocol = r"HKEY_CURRENT_USER\Software\Classes\nova\shell\open\command";
        let shared = r"HKEY_CURRENT_USER\Software\Classes\.mp4\OpenWithProgids";
        assert_eq!(scope(nova), Scope::NovaOwned);
        assert_eq!(scope(progid), Scope::NovaOwned);
        assert_eq!(scope(protocol), Scope::NovaOwned);
        assert_eq!(scope(shared), Scope::Shared);
        assert_eq!(
            scope(r"HKEY_CURRENT_USER\Software\Classes\novaplayer"),
            Scope::Shared
        );
        assert!(is_nova_value(&RegistryValueRef {
            key: shared.into(),
            name: "NovaPlayer.Video".into(),
        }));
        assert!(!is_nova_value(&RegistryValueRef {
            key: shared.into(),
            name: "OtherPlayer.Video".into(),
        }));
        assert!(!is_nova_value(&RegistryValueRef {
            key: r"HKEY_CURRENT_USER\Software\RegisteredApplications".into(),
            name: "OtherPlayer".into(),
        }));
        let root = RegistryRoot { prefix: "" };
        assert!(matches!(
            delete_tree(&root, shared),
            Err(ApplyError::InvalidKey(_))
        ));
        let journal = [JournalEntry::CreatedKey {
            key: shared.to_owned(),
        }];
        assert!(rollback(&journal, &root).is_empty());
    }

    #[test]
    fn apply_plan_creates_keys_then_sets_values_in_order() {
        let root_key = r"HKEY_CURRENT_USER\Software\NovaPlayer\Capabilities";
        let open_with = r"HKEY_CURRENT_USER\Software\Classes\.mp4\OpenWithProgids";
        let desired = plan(vec![
            sz(root_key, "ApplicationName", "Nova Player"),
            sz(open_with, "NovaPlayer.Video", ""),
            dword(root_key, "Version", "1"),
        ]);
        let mut current = desired.values[0].clone();
        current.value = "stale".into();
        let stale = RegistryValue {
            key: root_key.into(),
            name: "NovaPlayer.Retired".into(),
            value: "old".into(),
            kind: RegistryKind::Sz,
        };
        let foreign = sz(open_with, "OtherPlayer.Video", "");
        let snap = snapshot(
            vec![current, stale.clone(), foreign],
            &[root_key, open_with],
        );
        let operations = plan_apply(&desired, &snap);
        assert!(!operations
            .iter()
            .any(|op| matches!(op, Operation::DeleteTree { .. })));
        assert!(operations.iter().all(|op| !matches!(op, Operation::DeleteValue { reference } if reference.name == "OtherPlayer.Video")));
        let positions: Vec<usize> = operations
            .iter()
            .enumerate()
            .filter_map(|(index, op)| matches!(op, Operation::SetValue { .. }).then_some(index))
            .collect();
        assert_eq!(positions, vec![0, 1, 2]);
        assert_eq!(
            operations.last(),
            Some(&Operation::DeleteValue {
                reference: stale.reference(),
            })
        );
    }

    #[test]
    fn revert_plan_deletes_only_nova_values_and_nova_keys() {
        let nova_key = r"HKEY_CURRENT_USER\Software\NovaPlayer\Capabilities";
        let shared_key = r"HKEY_CURRENT_USER\Software\Classes\.mp4\OpenWithProgids";
        let plan = plan(vec![
            sz(nova_key, "ApplicationName", "Nova Player"),
            sz(shared_key, "NovaPlayer.Video", ""),
        ]);
        let snap = snapshot(
            vec![
                plan.values[0].clone(),
                plan.values[1].clone(),
                sz(shared_key, "OtherPlayer.Video", ""),
            ],
            &[nova_key, shared_key],
        );
        let operations = plan_revert(&plan, &snap);
        assert!(!operations.iter().any(|op| matches!(op, Operation::DeleteValue { reference } if reference.name == "OtherPlayer.Video")));
        let trees: Vec<&str> = operations
            .iter()
            .filter_map(|op| match op {
                Operation::DeleteTree { key } => Some(key.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(trees, vec![nova_key]);
    }

    #[test]
    fn migration_plan_moves_legacy_playlist_entries_once() {
        let app = AppIdentity::new(r"C:\Program Files\Nova Player\nova-player.exe").unwrap();
        let desired = RegistryPlan::new(&app).unwrap();
        let open_with = |extension: &str| {
            format!(r"HKEY_CURRENT_USER\Software\Classes\{extension}\OpenWithProgids")
        };
        let mut state = RegistryState::new();
        let legacy_video = sz(&open_with(".m3u"), "NovaPlayer.Video", "");
        let legacy_audio = sz(FILE_ASSOCIATIONS, ".m3u8", "NovaPlayer.Audio");
        let current_playlist = sz(&open_with(".m3u8"), "NovaPlayer.Playlist", "");
        for value in [&legacy_video, &legacy_audio, &current_playlist] {
            state.insert(value.reference(), value.clone());
        }
        let migration = migration_plan(&state, &desired);
        assert_eq!(
            migration.remove,
            vec![legacy_video.reference(), legacy_audio.reference()]
        );
        assert!(!migration
            .set
            .iter()
            .any(|value| value.reference() == current_playlist.reference()));
        let playlist_sets: Vec<&str> = migration
            .set
            .iter()
            .filter_map(|value| desired_playlist(value).then_some(value.key.as_str()))
            .collect();
        assert!(playlist_sets.contains(&open_with(".m3u").as_str()));
        assert!(playlist_sets.contains(&FILE_ASSOCIATIONS));
        assert_eq!(playlist_sets.len(), 3); // .m3u OpenWith, .m3u8 FileAssociations, .m3u FileAssociations
        assert_eq!(
            migration_plan(&RegistryState::new(), &desired).remove.len(),
            0
        );
        let mut migrated = desired.values.clone();
        migrated.retain(|value| !migration.remove.contains(&value.reference()));
        for value in &migration.set {
            migrated.push(value.clone());
        }
        let applied = snapshot(migrated, &[]);
        assert!(migration_plan(&applied.state, &desired).is_empty());
    }

    #[test]
    fn dry_run_only_plans_and_never_writes() {
        let prefix = unique_sandbox_prefix();
        let root = RegistryRoot { prefix: &prefix };
        let plan = sandbox_plan();
        let report = run(&plan, &ApplyOptions { dry_run: true }, &root).unwrap();
        assert!(report.dry_run);
        assert_eq!(report.journal, 0);
        let empty = read_snapshot(&plan, &root).unwrap();
        assert_eq!(report.operations, plan_apply(&plan, &empty).len());
        match open_key(&root, &plan.values[0].key, KEY_READ) {
            Err(ApplyError::KeyNotFound(_)) | Err(ApplyError::AccessDenied(_)) => {}
            Ok(_) => panic!("dry run created a sandbox key"),
            Err(error) => panic!("unexpected sandbox read: {error}"),
        }
        let revert_report = revert_inner(&plan, &root, true).unwrap();
        assert!(revert_report.dry_run);
        assert_eq!(revert_report.journal, 0);
    }

    #[test]
    fn command_line_helpers_are_quoted_strings_only() {
        let exe = r"C:\Program Files\Nova Player\nova-player.exe";
        assert_eq!(
            helper_command_line(exe, ApplyAction::Apply).unwrap(),
            format!("\"{exe}\" \"--associations\" \"apply\"")
        );
        assert_eq!(
            helper_command_line(exe, ApplyAction::Revert).unwrap(),
            format!("\"{exe}\" \"--associations\" \"revert\"")
        );
        assert_eq!(
            helper_command_line(exe, ApplyAction::DryRun).unwrap(),
            format!("\"{exe}\" \"--associations\" \"apply\" \"--dry-run\"")
        );
        assert_eq!(ApplyAction::DryRun.as_str(), "dry-run");
        assert!(helper_command_line("a|b", ApplyAction::Apply).is_err());
    }

    #[test]
    fn win32_errors_are_typed() {
        assert_eq!(
            win32_error("open", "key", ERROR_ACCESS_DENIED),
            ApplyError::AccessDenied("key".into())
        );
        assert_eq!(
            win32_error("open", "key", ERROR_FILE_NOT_FOUND),
            ApplyError::KeyNotFound("key".into())
        );
        assert!(matches!(
            win32_error("open", "key", ERROR_MORE_DATA),
            ApplyError::Win32 { code, .. } if code == ERROR_MORE_DATA.0
        ));
    }

    fn unique_sandbox_prefix() -> String {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        format!(
            r"Software\NovaPlayerTest\nova-{}-{nanos}",
            std::process::id()
        )
    }

    fn sandbox_plan() -> RegistryPlan {
        plan(vec![
            sz(
                r"HKEY_CURRENT_USER\Software\Classes\NovaPlayer.Video",
                "",
                "Nova Video File",
            ),
            sz(
                r"HKEY_CURRENT_USER\Software\Classes\NovaPlayer.Video\shell\open\command",
                "",
                r#""C:\Program Files\Nova Player\nova-player.exe" "%1""#,
            ),
            sz(
                r"HKEY_CURRENT_USER\Software\Classes\.mp4\OpenWithProgids",
                "NovaPlayer.Video",
                "",
            ),
            sz(
                r"HKEY_CURRENT_USER\Software\NovaPlayer\Capabilities",
                "ApplicationName",
                "Nova Player",
            ),
            dword(
                r"HKEY_CURRENT_USER\Software\NovaPlayer\ShellIntegration",
                "Version",
                "1",
            ),
        ])
    }

    fn clean_sandbox(prefix: &str) {
        let path = wide(prefix);
        unsafe {
            let _ = RegDeleteTreeW(HKEY_CURRENT_USER, PCWSTR(path.as_ptr()));
        }
    }

    #[test]
    fn sandbox_apply_and_revert_roundtrip() {
        let Some(prefix) =
            std::env::var_os("NOVA_ASSOCIATION_APPLY_TEST").map(|_| unique_sandbox_prefix())
        else {
            return;
        };
        let root = RegistryRoot { prefix: &prefix };
        let plan = sandbox_plan();
        clean_sandbox(&prefix);
        let applied = run(&plan, &ApplyOptions::default(), &root).unwrap();
        assert_eq!(applied.operations, plan.values.len());
        assert!(applied.journal > 0);
        let current = read_snapshot(&plan, &root).unwrap();
        for value in &plan.values {
            assert_eq!(current.state.get(&value.reference()), Some(value));
        }
        let second = run(&plan, &ApplyOptions::default(), &root).unwrap();
        assert_eq!(second.operations, 0);
        assert!(second.diff.unchanged.len() == plan.values.len());
        let reverted = revert_inner(&plan, &root, false).unwrap();
        assert!(reverted.operations > 0);
        let after = read_snapshot(&plan, &root).unwrap();
        assert!(after
            .state
            .values()
            .all(|value| value.value != "Nova Video File"));
        clean_sandbox(&prefix);
    }

    #[test]
    #[ignore = "writes real HKCU associations; run explicitly with NOVA_ASSOCIATION_APPLY_LIVE=1"]
    fn live_apply_and_revert() {
        if std::env::var_os("NOVA_ASSOCIATION_APPLY_LIVE").is_none() {
            return;
        }
        let app = AppIdentity::new(r"C:\Program Files\Nova Player\nova-player.exe").unwrap();
        let plan = RegistryPlan::new(&app).unwrap();
        assert!(apply(&plan, &ApplyOptions::default()).unwrap().operations > 0);
        assert!(revert(&plan, &ApplyOptions::default()).unwrap().operations > 0);
    }
}
