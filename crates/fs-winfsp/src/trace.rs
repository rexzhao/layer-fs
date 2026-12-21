//! Optional per-mount request sample. No file names, token handles or raw IRP hints.
use std::ffi::c_void;
use std::hash::{BuildHasher, RandomState};
use std::io::Write;
use std::sync::Mutex;
use std::time::Instant;

const LIMIT: usize = 4096;

// WinFsp 2.2 winfsp.h: the first member of OPERATION_CONTEXT is Request.
type GetContext = unsafe extern "system" fn() -> *const *const Header;

#[repr(C)]
struct Header {
    version: u16,
    size: u16,
    kind: u32,
    hint: u64,
}

// fsctl.h FSP_FSCTL_TRANSACT_REQ, through Req.Create.ShareAccess.
// Only read these fields on a Create transaction, never copy the union or its padding.
#[repr(C)]
struct Create {
    header: Header,
    options: u32,
    attributes: u32,
    security: u32,
    allocation: u64,
    token: u64,
    desired: u32,
    granted: u32,
    share: u32,
}

#[derive(Default)]
struct Event {
    start_ns: u128,
    ns: u128,
    op: &'static str,
    dispatcher: u32,
    hint: u64,
    kind: u32,
    pid: u32,
    access: u32,
    share: u32,
    options: u32,
    context: usize,
    inode: u64,
    status: i32,
    path_id: u64,
    directory: bool,
}

#[derive(Default)]
struct Sample {
    events: Vec<Event>,
    skipped: usize,
}

impl Sample {
    fn push(&mut self, event: Event) {
        if self.events.len() < LIMIT {
            self.events.push(event);
        } else {
            self.skipped += 1;
        }
    }
}

pub(crate) struct Trace {
    start: Instant,
    hash: RandomState,
    get_context: Option<GetContext>,
    sample: Mutex<Sample>,
}

impl Trace {
    // SAFETY: the optional address must be the SDK export in the dispatcher DLL.
    pub(crate) unsafe fn new(address: Option<*const c_void>) -> Self {
        Self {
            start: Instant::now(),
            hash: RandomState::new(),
            get_context: address
                .map(|p| unsafe { std::mem::transmute::<*const c_void, GetContext>(p) }),
            sample: Mutex::new(Sample {
                events: Vec::with_capacity(LIMIT),
                skipped: 0,
            }),
        }
    }

    pub(crate) fn dump(&self) {
        let Ok(sample) = self.sample.lock() else {
            return;
        };
        let mut out = std::io::stderr().lock();
        let _ = writeln!(out, "p8trace skipped={}", sample.skipped);
        let _ = writeln!(out, "p8trace start_ns,ns,op,dispatcher,hint,kind,pid,access,share,disposition,options,context,inode,status,path_id,directory");
        for e in &sample.events {
            let _ = writeln!(
                out,
                "p8trace {},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{}",
                e.start_ns,
                e.ns,
                e.op,
                e.dispatcher,
                e.hint,
                e.kind,
                e.pid,
                e.access,
                e.share,
                e.options >> 24,
                e.options & 0xffffff,
                e.context,
                e.inode,
                e.status,
                e.path_id,
                u8::from(e.directory)
            );
        }
    }
}

pub(crate) struct Span<'a> {
    trace: &'a Trace,
    event: Event,
}

// SAFETY: called only from WinFsp dispatcher callbacks before stop/unload.
// The SDK exposes the dispatch thread, not the requesting thread.
#[inline]
pub(crate) unsafe fn begin<'a>(
    adapter: Option<&'a crate::DynAdapter>,
    op: &'static str,
) -> Option<Span<'a>> {
    let trace = adapter?.trace.as_deref()?;
    unsafe extern "system" {
        fn GetCurrentThreadId() -> u32;
    }
    let mut event = Event {
        op,
        start_ns: trace.start.elapsed().as_nanos(),
        dispatcher: unsafe { GetCurrentThreadId() },
        ..Event::default()
    };
    if let Some(get) = trace.get_context {
        // SAFETY: operation context and request live for this callback only.
        let ptr = unsafe { get().as_ref().copied().unwrap_or(std::ptr::null()) };
        if let Some(req) = unsafe { ptr.as_ref() } {
            event.kind = req.kind;
            event.hint = trace.hash.hash_one(req.hint);
            if req.kind == 1 && usize::from(req.size) >= std::mem::size_of::<Create>() {
                // SAFETY: checked Create discriminant and full prefix length.
                let c = unsafe { &*ptr.cast::<Create>() };
                event.pid = (c.token >> 32) as u32;
                event.access = c.desired;
                event.share = c.share;
                event.options = c.options;
            }
        }
    }
    Some(Span { trace, event })
}

// SAFETY: same dispatcher contract as begin, plus a nullable, NUL-terminated
// WinFsp file name. Do not scan or retain names when tracing is off.
#[inline]
pub(crate) unsafe fn begin_named<'a>(
    adapter: Option<&'a crate::DynAdapter>,
    op: &'static str,
    name: *const u16,
) -> Option<Span<'a>> {
    let mut span = unsafe { begin(adapter, op) }?;
    if !name.is_null() {
        let len = unsafe { crate::boundary::utf16_len(name) };
        let units = unsafe { std::slice::from_raw_parts(name, len) };
        // Exact spelling, scoped to this mount's random key. No raw paths in the sample.
        span.event.path_id = span.trace.hash.hash_one(units);
    }
    Some(span)
}

impl Span<'_> {
    // SAFETY: successful Open/Create must have initialized both outputs.
    pub(crate) unsafe fn finish_open(
        mut self,
        status: i32,
        context: *mut *mut c_void,
        info: *mut crate::abi::FileInfo,
    ) {
        if status == 0 {
            self.event.directory = unsafe { (*info).file_attributes } & 0x10 != 0;
            unsafe { self.finish(status, *context, (*info).index_number) };
        } else {
            self.finish(status, std::ptr::null_mut(), 0);
        }
    }

    pub(crate) fn finish(mut self, status: i32, context: *mut c_void, inode: u64) {
        self.event.ns = self.trace.start.elapsed().as_nanos() - self.event.start_ns;
        self.event.status = status;
        // Our FileContext is an integer id, never an address.
        self.event.context = context as usize;
        self.event.inode = inode;
        if let Ok(mut sample) = self.trace.sample.lock() {
            sample.push(self.event);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sdk_layout() {
        use std::mem::offset_of;
        assert_eq!(offset_of!(Header, hint), 8);
        assert_eq!(offset_of!(Create, options), 16);
        assert_eq!(offset_of!(Create, token), 40);
        assert_eq!(offset_of!(Create, desired), 48);
        assert_eq!(offset_of!(Create, share), 56);
    }

    #[test]
    fn open_trace_distinguishes_directories_from_files() {
        let trace = unsafe { Trace::new(None) };
        for file_attributes in [0x11, 0x80] {
            let mut info = crate::abi::FileInfo { file_attributes, ..Default::default() };
            let mut context = std::ptr::null_mut();
            let span = Span { trace: &trace, event: Event::default() };
            unsafe { span.finish_open(0, &mut context, &mut info) };
        }
        let sample = trace.sample.lock().unwrap();
        assert!(sample.events[0].directory);
        assert!(!sample.events[1].directory);
    }

    #[test]
    fn failed_open_does_not_read_outputs() {
        let trace = unsafe { Trace::new(None) };
        let span = Span {
            trace: &trace,
            event: Event::default(),
        };
        unsafe { span.finish_open(-1, std::ptr::null_mut(), std::ptr::null_mut()) };
        let sample = trace.sample.lock().unwrap();
        assert_eq!(sample.events[0].status, -1);
        assert_eq!(sample.events[0].context, 0);
    }

    #[test]
    fn bounded_sample_counts_skipped_events() {
        let mut sample = Sample::default();
        for _ in 0..LIMIT + 2 {
            sample.push(Event::default());
        }
        assert_eq!(sample.events.len(), LIMIT);
        assert_eq!(sample.skipped, 2);
    }
}
