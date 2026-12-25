//! Metadata for an empty NSObject subclass in the 64-bit Apple Objective-C ABI.
//! NSBundle.classNamed: checks the image owning the class. Runtime-only classes
//! belong to the host, so the AU factory needs an entry in the Mach-O class list.
//! All behavior is installed by gui::register_classes on first UI discovery.
use crate::prelude::AuPlugin;
use std::{ffi::c_void, ptr};

extern "C" {
    #[link_name = "OBJC_CLASS_$_NSObject"]
    static OBJECT: u8;
    #[link_name = "OBJC_METACLASS_$_NSObject"]
    static META: u8;
    #[link_name = "_objc_empty_cache"]
    static CACHE: u8;
}

// class_ro_t for a class with no declared methods, protocols, ivars or properties.
#[repr(C)]
pub struct Info {
    flags: u32,
    start: u32,
    size: u32,
    reserved: u32,
    layout: usize,
    name: *const u8,
    empty: [usize; 5],
}
// SAFETY: Names point to static nul-terminated storage. The runtime reads this record.
unsafe impl Sync for Info {}
impl Info {
    pub const fn new(name: &'static [u8; 34], meta: bool) -> Self {
        let size = if meta { 40 } else { 8 };
        Self {
            flags: meta as u32,
            start: size,
            size,
            reserved: 0,
            layout: 0,
            name: name.as_ptr(),
            empty: [0; 5],
        }
    }
}

// objc_class is rewritten by libobjc during image loading, so both class
// records must be mutable and referenced exclusively through raw pointers.
#[repr(C)]
pub struct Record {
    isa: *const c_void,
    superclass: *const u8,
    cache: *const u8,
    reserved: usize,
    info: &'static Info,
}
impl Record {
    pub const fn new(info: &'static Info, meta: *mut Record) -> Self {
        let is_meta = info.flags == 1;
        Self {
            isa: if is_meta {
                ptr::addr_of!(META).cast()
            } else {
                meta.cast()
            },
            superclass: if is_meta {
                ptr::addr_of!(META)
            } else {
                ptr::addr_of!(OBJECT)
            },
            cache: ptr::addr_of!(CACHE),
            reserved: 0,
            info,
        }
    }
}
#[repr(transparent)]
pub struct ClassRef(pub *mut Record);
// SAFETY: Only the Objective-C runtime dereferences this pointer.
unsafe impl Sync for ClassRef {}

// Class names are global. Encode both FourCCs so punctuation and spaces are safe.
pub const fn name<P: AuPlugin>() -> [u8; 34] {
    let mut result = *b"NihPlugAUFactory_0000000000000000\0";
    let hex = b"0123456789ABCDEF";
    let mut i = 0;
    while i < 8 {
        let b = if i < 4 {
            P::AU_MANUFACTURER[i]
        } else {
            P::AU_SUBTYPE[i - 4]
        };
        result[17 + 2 * i] = hex[(b >> 4) as usize];
        result[18 + 2 * i] = hex[(b & 15) as usize];
        i += 1;
    }
    result
}
