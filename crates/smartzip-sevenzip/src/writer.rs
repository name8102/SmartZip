//! IOutArchive, IArchiveUpdateCallback and IOutStream for 7-Zip 26.06.
//! COM references own an Arc. Callbacks may run on encoder threads; all mutable
//! state is synchronized, and only regular files are handed to the encoder.
use super::*;
use std::{
    ffi::c_void,
    fs::File,
    sync::atomic::{AtomicU64, Ordering},
};

#[derive(Clone)]
pub enum WriteData {
    Directory,
    File(PathBuf),
    Symlink(String),
    /// Index in the already-open input archive; ask the handler to copy the data.
    Original {
        index: u32,
        rename: bool,
    },
}

#[derive(Clone)]
pub struct UpdateItem {
    pub name: String,
    pub data: WriteData,
    pub size: u64,
    pub directory: bool,
    pub modified: Option<u64>,
    pub unix_mode: Option<u32>,
}

#[derive(Default)]
pub struct WriterOptions {
    pub format: String,
    pub properties: BTreeMap<String, String>,
    pub password: Option<String>,
}

#[repr(C)]
struct ArchiveOut {
    base: Unknown,
    update: unsafe extern "system" fn(*mut c_void, *mut c_void, u32, *mut c_void) -> Hr,
}
#[repr(C)]
struct SetProperties {
    base: Unknown,
    set: unsafe extern "system" fn(*mut c_void, *const *const Wide, *const Variant, u32) -> Hr,
}
#[repr(C)]
struct Update {
    base: Unknown,
    total: unsafe extern "system" fn(*mut c_void, u64) -> Hr,
    completed: unsafe extern "system" fn(*mut c_void, *const u64) -> Hr,
    info: unsafe extern "system" fn(*mut c_void, u32, *mut i32, *mut i32, *mut u32) -> Hr,
    property: unsafe extern "system" fn(*mut c_void, u32, u32, *mut Variant) -> Hr,
    stream: unsafe extern "system" fn(*mut c_void, u32, *mut *mut c_void) -> Hr,
    result: unsafe extern "system" fn(*mut c_void, i32) -> Hr,
}
#[repr(C)]
struct Password2 {
    base: Unknown,
    get: unsafe extern "system" fn(*mut c_void, *mut i32, *mut *mut Wide) -> Hr,
}
#[repr(C)]
struct FileOut {
    base: Unknown,
    write: unsafe extern "system" fn(*mut c_void, *const c_void, u32, *mut u32) -> Hr,
    seek: unsafe extern "system" fn(*mut c_void, i64, u32, *mut u64) -> Hr,
    resize: unsafe extern "system" fn(*mut c_void, u64) -> Hr,
}

#[repr(C)]
struct Context {
    table: &'static Update,
    password_table: &'static Password2,
    api: Arc<Api>,
    shared: Arc<Shared>,
    password: Option<String>,
    total: AtomicU64,
    utf16_names: bool,
    items: Vec<UpdateItem>,
}
#[repr(C)]
struct Output {
    table: &'static FileOut,
    shared: Arc<Shared>,
    file: Mutex<File>,
}

unsafe extern "system" fn add<T>(this: *mut c_void) -> u32 {
    Arc::<T>::increment_strong_count(this.cast());
    2
}
unsafe extern "system" fn release<T>(this: *mut c_void) -> u32 {
    let arc = Arc::<T>::from_raw(this.cast());
    Arc::strong_count(&arc).saturating_sub(1) as u32
}
unsafe fn owner(this: *mut c_void) -> *mut c_void {
    this.byte_sub(std::mem::offset_of!(Context, password_table))
}
unsafe extern "system" fn password_add(this: *mut c_void) -> u32 {
    add::<Context>(owner(this))
}
unsafe extern "system" fn password_release(this: *mut c_void) -> u32 {
    release::<Context>(owner(this))
}
unsafe extern "system" fn password_query(
    this: *mut c_void,
    id: *const Guid,
    out: *mut *mut c_void,
) -> Hr {
    query(owner(this), id, out)
}
unsafe extern "system" fn query(this: *mut c_void, id: *const Guid, out: *mut *mut c_void) -> Hr {
    *out = ptr::null_mut();
    if *id == UNKNOWN || *id == iid(6, 0x80) || *id == iid(0, 5) {
        *out = this;
    } else if *id == iid(5, 0x11) {
        *out = this.byte_add(std::mem::offset_of!(Context, password_table));
    } else {
        return NO_INTERFACE;
    }
    add::<Context>(this);
    OK
}

unsafe extern "system" fn pass(this: *mut c_void, defined: *mut i32, out: *mut *mut Wide) -> Hr {
    let s = &*owner(this).cast::<Context>();
    callbacks::guarded(&s.shared, || {
        *out = ptr::null_mut();
        *defined = 0;
        if let Some(password) = s.password.as_ref() {
            match s.api.utf16(password) {
                Ok(p) => {
                    *out = p;
                    *defined = 1;
                }
                Err(hr) => return hr,
            }
        }
        OK
    })
}
unsafe extern "system" fn total(this: *mut c_void, n: u64) -> Hr {
    let s = &*this.cast::<Context>();
    s.total.store(n, Ordering::Relaxed);
    OK
}
unsafe extern "system" fn completed(this: *mut c_void, n: *const u64) -> Hr {
    let s = &*this.cast::<Context>();
    callbacks::guarded(&s.shared, || {
        s.shared.progress(
            n.as_ref().copied().unwrap_or(0),
            Some(s.total.load(Ordering::Relaxed)),
        )
    })
}
unsafe extern "system" fn info(
    this: *mut c_void,
    i: u32,
    data: *mut i32,
    props: *mut i32,
    index: *mut u32,
) -> Hr {
    let s = &*this.cast::<Context>();
    callbacks::guarded(&s.shared, || {
        let Some(item) = s.items.get(i as usize) else {
            return FAIL;
        };
        let (d, p, ix) = match item.data {
            WriteData::Original { index, rename } => (0, i32::from(rename), index),
            _ => (1, 1, u32::MAX),
        };
        if !data.is_null() {
            *data = d
        }
        if !props.is_null() {
            *props = p
        }
        if !index.is_null() {
            *index = ix
        }
        OK
    })
}
unsafe extern "system" fn property(this: *mut c_void, i: u32, key: u32, out: *mut Variant) -> Hr {
    let s = &*this.cast::<Context>();
    callbacks::guarded(&s.shared, || {
        *out = Variant::empty();
        let Some(item) = s.items.get(i as usize) else {
            return FAIL;
        };
        let kind = match &item.data {
            WriteData::Symlink(target) => {
                if key == 54 {
                    return match s.api.string(target) {
                        Ok(p) => {
                            (*out).kind = 8;
                            (*out).value.text = p;
                            OK
                        }
                        Err(hr) => hr,
                    };
                }
                0o120000
            }
            _ if item.directory => 0o040000,
            _ => 0o100000,
        };
        let mode = item.unix_mode.map(|v| (v & 0o777) | kind);
        let (kind, number) = match key {
            3 => {
                let path = if s.utf16_names {
                    s.api.utf16(&item.name)
                } else {
                    s.api.string(&item.name)
                };
                match path {
                    Ok(p) => {
                        (*out).kind = 8;
                        (*out).value.text = p;
                        return OK;
                    }
                    Err(hr) => return hr,
                }
            }
            6 => (11, if item.directory { 0xffff } else { 0 }),
            7 => (21, item.size),
            9 => (
                19,
                mode.map_or(0, |m| (u64::from(m) << 16) | 0x8000)
                    | if item.directory { 0x10 } else { 0x20 },
            ),
            12 if item.modified.is_some() => (64, item.modified.unwrap()),
            53 if mode.is_some() => (19, u64::from(mode.unwrap())),
            _ => return OK,
        };
        (*out).kind = kind;
        (*out).value.number = number;
        OK
    })
}
impl WriteData {
    /// Open only the input itself; never turn a symlink into its referent.
    pub fn reader(&self, size: u64) -> io::Result<Box<dyn ReadSeek + Send>> {
        match self {
            Self::File(path) => {
                let mut open = File::options();
                open.read(true);
                #[cfg(unix)]
                {
                    use std::os::unix::fs::OpenOptionsExt;
                    open.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
                }
                let file = open.open(path)?;
                let m = file.metadata()?;
                if !m.is_file() || m.len() != size {
                    return Err(io::Error::other("input changed"));
                }
                Ok(Box::new(file))
            }
            Self::Symlink(target) => Ok(Box::new(std::io::Cursor::new(target.as_bytes().to_vec()))),
            _ => Err(io::Error::other("member has no new input stream")),
        }
    }
}
unsafe extern "system" fn stream(this: *mut c_void, i: u32, out: *mut *mut c_void) -> Hr {
    let s = &*this.cast::<Context>();
    callbacks::guarded(&s.shared, || {
        *out = ptr::null_mut();
        if s.shared.cancelled() {
            return ABORT;
        }
        let Some(item) = s.items.get(i as usize) else {
            return FAIL;
        };
        if item.directory {
            return OK;
        }
        match item.data.reader(item.size) {
            Ok(file) => {
                let com = callbacks::input(Arc::new(Mutex::new(file)), s.shared.clone());
                *out = com.0;
                std::mem::forget(com);
                OK
            }
            Err(e) => {
                s.shared
                    .record("open input", Some(i), Some(item.name.clone()), e);
                FAIL
            }
        }
    })
}
unsafe extern "system" fn result(_this: *mut c_void, result: i32) -> Hr {
    if result == 0 {
        OK
    } else {
        FAIL
    }
}
unsafe extern "system" fn out_query(
    this: *mut c_void,
    id: *const Guid,
    out: *mut *mut c_void,
) -> Hr {
    *out = ptr::null_mut();
    if *id != UNKNOWN && *id != iid(3, 2) && *id != iid(3, 4) {
        return NO_INTERFACE;
    }
    *out = this;
    add::<Output>(this);
    OK
}
impl Output {
    fn with(&self, f: impl FnOnce(&mut File) -> io::Result<()>) -> Hr {
        callbacks::guarded(&self.shared, || {
            if self.shared.cancelled() {
                return ABORT;
            }
            match f(&mut self.file.lock().unwrap_or_else(|e| e.into_inner())) {
                Ok(()) => OK,
                Err(e) => {
                    self.shared.record("write archive", None, None, e);
                    FAIL
                }
            }
        })
    }
}
unsafe extern "system" fn write(
    this: *mut c_void,
    bytes: *const c_void,
    n: u32,
    done: *mut u32,
) -> Hr {
    if !done.is_null() {
        *done = 0;
    }
    let out = &*this.cast::<Output>();
    out.with(|file| {
        if n != 0 {
            file.write_all(std::slice::from_raw_parts(bytes.cast(), n as usize))?;
        }
        if !done.is_null() {
            *done = n;
        }
        Ok(())
    })
}
unsafe extern "system" fn seek(this: *mut c_void, n: i64, whence: u32, done: *mut u64) -> Hr {
    let out = &*this.cast::<Output>();
    out.with(|file| {
        let at = match whence {
            0 if n >= 0 => SeekFrom::Start(n as u64),
            1 => SeekFrom::Current(n),
            2 => SeekFrom::End(n),
            _ => return Err(io::Error::other("invalid archive seek")),
        };
        let pos = file.seek(at)?;
        if !done.is_null() {
            *done = pos;
        }
        Ok(())
    })
}
unsafe extern "system" fn resize(this: *mut c_void, n: u64) -> Hr {
    (&*this.cast::<Output>()).with(|file| file.set_len(n))
}
static FILE_OUT: FileOut = FileOut {
    base: Unknown {
        query: out_query,
        add: add::<Output>,
        release: release::<Output>,
    },
    write,
    seek,
    resize,
};
static UPDATE: Update = Update {
    base: Unknown {
        query,
        add: add::<Context>,
        release: release::<Context>,
    },
    total,
    completed,
    info,
    property,
    stream,
    result,
};
static PASSWORD: Password2 = Password2 {
    base: Unknown {
        query: password_query,
        add: password_add,
        release: password_release,
    },
    get: pass,
};

unsafe fn interface(object: &Com, id: Guid) -> Result<Com, Error> {
    let mut raw = ptr::null_mut();
    let hr = (object.table::<Unknown>().query)(object.0, &id, &mut raw);
    if hr != OK || raw.is_null() {
        return Err(Error::hr("unsupported 7-Zip writer interface", hr));
    }
    Ok(Com(raw))
}

impl Api {
    fn set_properties(&self, archive: &Com, props: &BTreeMap<String, String>) -> Result<(), Error> {
        if props.is_empty() {
            return Ok(());
        }
        let setter = unsafe { interface(archive, iid(6, 3))? };
        let names: Vec<_> = props
            .keys()
            .map(|k| wide(k).into_iter().chain([0]).collect::<Vec<_>>())
            .collect();
        let pointers: Vec<_> = names.iter().map(|v| v.as_ptr()).collect();
        let mut values = Vec::new();
        for (k, value) in props {
            if let Ok(number) = value.parse::<u32>() {
                if !k.bytes().all(|b| b.is_ascii_digit()) {
                    values.push(Variant {
                        kind: 19,
                        reserved: [0; 3],
                        value: Value {
                            number: number as u64,
                        },
                    });
                    continue;
                }
            }
            let p = self.string(value);
            match p {
                Ok(text) => values.push(Variant {
                    kind: 8,
                    reserved: [0; 3],
                    value: Value { text },
                }),
                Err(hr) => {
                    for v in &mut values {
                        unsafe {
                            (self.clear)(v);
                        }
                    }
                    return Err(Error::hr("property allocation failed", hr));
                }
            }
        }
        let hr = unsafe {
            (setter.table::<SetProperties>().set)(
                setter.0,
                pointers.as_ptr(),
                values.as_ptr(),
                values.len() as u32,
            )
        };
        for v in &mut values {
            unsafe {
                (self.clear)(v);
            }
        }
        if hr != OK {
            return Err(Error::hr("unsupported 7-Zip format properties", hr));
        }
        Ok(())
    }
}

impl Library {
    /// Emits a new stream, never writing to an already-open input archive.
    /// Existing compressed data is available only when source and handler match.
    pub fn write(
        &self,
        source: Option<&mut Session>,
        file: File,
        items: Vec<UpdateItem>,
        options: WriterOptions,
        control: Arc<dyn Control>,
    ) -> Result<(), Error> {
        let count = u32::try_from(items.len()).map_err(|_| Error::message("too many members"))?;
        if items.iter().any(|i| i.name.contains('\0'))
            || options
                .properties
                .iter()
                .any(|(k, v)| k.contains('\0') || v.contains('\0'))
        {
            return Err(Error::message("invalid NUL in writer parameters"));
        }
        let shared = Arc::new(Shared::new(control));
        let out = Com(Arc::into_raw(Arc::new(Output {
            table: &FILE_OUT,
            shared: shared.clone(),
            file: Mutex::new(file),
        }))
        .cast_mut()
        .cast());
        let cb = Com(Arc::into_raw(Arc::new(Context {
            table: &UPDATE,
            password_table: &PASSWORD,
            shared: shared.clone(),
            api: self.api.clone(),
            utf16_names: matches!(options.format.as_str(), "7z" | "wim"),
            password: options.password,
            total: AtomicU64::new(0),
            items,
        }))
        .cast_mut()
        .cast());
        let hr = unsafe {
            let archive = if let Some(session) = source {
                if !Arc::ptr_eq(&self.api, &session.api)
                    || !session.format.eq_ignore_ascii_case(&options.format)
                {
                    return Err(Error::message("incompatible source archive"));
                }
                interface(&session.archive, iid(6, 0xa0))?
            } else {
                let handler = self
                    .handlers
                    .iter()
                    .find(|h| h.format.name.eq_ignore_ascii_case(&options.format))
                    .ok_or_else(|| Error::message("unknown output handler"))?;
                let mut raw = ptr::null_mut();
                let hr = (self.api.create)(&handler.class, &iid(6, 0xa0), &mut raw);
                if hr != OK || raw.is_null() {
                    return Err(Error::hr("cannot create native archive writer", hr));
                }
                Com(raw)
            };
            self.api.set_properties(&archive, &options.properties)?;
            (archive.table::<ArchiveOut>().update)(archive.0, out.0, count, cb.0)
        };
        if hr != OK || !shared.errors().is_empty() {
            return Err(shared.error("7-Zip failed to write archive", hr, ArchiveFlags::default()));
        }
        Ok(())
    }
}
