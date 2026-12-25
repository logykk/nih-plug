//! After bundling the effects, run `cargo run --example au_gui` on macOS.
//! Exercise the Cocoa host contract on AppKit's main thread without installing plugins.
#[cfg(not(all(target_os = "macos", feature = "au")))]
fn main() {}

#[cfg(all(target_os = "macos", feature = "au"))]
fn main() {
    unsafe { host::run() }
}

#[cfg(all(target_os = "macos", feature = "au"))]
mod host {
    #![allow(unexpected_cfgs)] // objc 0.2 checks cargo-clippy at the call site.
    use cocoa_foundation::foundation::{NSRect, NSSize};
    use coreaudio_sys::*;
    use objc::{
        class, msg_send,
        runtime::{Class, Object, Protocol, YES},
        sel, sel_impl,
    };
    use std::{
        ffi::{c_void, CString},
        mem, ptr,
    };
    #[link(name = "AppKit", kind = "framework")]
    extern "C" {}

    pub unsafe fn run() {
        let pool: *mut Object = msg_send![class!(NSAutoreleasePool), new];
        let _app: *mut Object = msg_send![class!(NSApplication), sharedApplication];
        for (name, code) in [
            ("Crisp", *b"Crsp"),
            ("Diopser", *b"Diop"),
            ("Spectral Compressor", *b"SpCo"),
            ("Safety Limiter", *b"SfLm"),
        ] {
            check(name, code);
        }
        let _: () = msg_send![pool, drain];
    }

    unsafe fn check(name: &str, code: [u8; 4]) {
        let bundle = std::path::Path::new("target/bundled")
            .join(format!("{name}.component"))
            .canonicalize()
            .unwrap();
        let file = CString::new(
            bundle
                .join("Contents/MacOS")
                .join(name)
                .as_os_str()
                .as_encoded_bytes(),
        )
        .unwrap();
        // A host may already have another format of this plugin loaded.
        let clap = CString::new(
            bundle
                .with_extension("clap")
                .join("Contents/MacOS")
                .join(name)
                .as_os_str()
                .as_encoded_bytes(),
        )
        .unwrap();
        assert!(!libc::dlopen(clap.as_ptr(), libc::RTLD_LOCAL | libc::RTLD_NOW).is_null());
        let lib = libc::dlopen(file.as_ptr(), libc::RTLD_LOCAL | libc::RTLD_NOW);
        assert!(!lib.is_null());
        let factory = libc::dlsym(lib, c"NIHPlugAUFactory".as_ptr());
        assert!(!factory.is_null());
        let desc = AudioComponentDescription {
            componentType: kAudioUnitType_Effect,
            componentSubType: u32::from_be_bytes(code),
            componentManufacturer: u32::from_be_bytes(*b"RvDH"),
            ..Default::default()
        };
        let label = core_foundation::string::CFString::new(&format!("NIH: {name}"));
        use core_foundation::base::TCFType;
        let component = AudioComponentRegister(
            &desc,
            label.as_CFTypeRef().cast(),
            256,
            mem::transmute::<*mut c_void, AudioComponentFactoryFunction>(factory),
        );
        assert!(!component.is_null());
        let mut unit = ptr::null_mut();
        assert_eq!(AudioComponentInstanceNew(component, &mut unit), 0);
        let mut size = 0;
        let result = AudioUnitGetPropertyInfo(
            unit,
            kAudioUnitProperty_CocoaUI,
            0,
            0,
            &mut size,
            ptr::null_mut(),
        );
        if name == "Safety Limiter" {
            assert_eq!(result, kAudioUnitErr_InvalidProperty);
            assert_eq!(AudioComponentInstanceDispose(unit), 0);
            println!("{name}: generic editor");
            return;
        }
        assert_eq!(result, 0);
        assert_eq!(size as usize, mem::size_of::<AudioUnitCocoaViewInfo>());
        let mut info = AudioUnitCocoaViewInfo::default();
        assert_eq!(
            AudioUnitGetProperty(
                unit,
                kAudioUnitProperty_CocoaUI,
                0,
                0,
                ptr::addr_of_mut!(info).cast(),
                &mut size
            ),
            0
        );
        let url = info.mCocoaAUViewBundleLocation as *mut Object;
        let class_name = info.mCocoaAUViewClass[0] as *mut Object;
        let nsbundle: *mut Object = msg_send![class!(NSBundle),bundleWithURL:url];
        assert!(!nsbundle.is_null());
        let class: *const Class = msg_send![nsbundle,classNamed:class_name];
        assert!(
            !class.is_null(),
            "{name}: NSBundle could not find view class"
        );
        let proto = Protocol::get("AUCocoaUIBase").unwrap();
        let conforms: bool = msg_send![class,conformsToProtocol:proto];
        assert!(conforms);
        let factory: *mut Object = msg_send![class, new];
        let version: u32 = msg_send![factory, interfaceVersion];
        assert_eq!(version, 0);
        let mut bytes = 0;
        assert_eq!(
            AudioUnitGetPropertyInfo(
                unit,
                kAudioUnitProperty_ParameterList,
                0,
                0,
                &mut bytes,
                ptr::null_mut()
            ),
            0
        );
        let mut ids = vec![0u32; bytes as usize / 4];
        assert_eq!(
            AudioUnitGetProperty(
                unit,
                kAudioUnitProperty_ParameterList,
                0,
                0,
                ids.as_mut_ptr().cast(),
                &mut bytes
            ),
            0
        );
        for value in [1.0, 0.0] {
            let inner: *mut Object = msg_send![class!(NSAutoreleasePool), new];
            let view: *mut Object = msg_send![factory,uiViewForAudioUnit:unit.cast::<c_void>() withSize:NSSize::new(0.,0.)];
            assert!(!view.is_null());
            let frame: NSRect = msg_send![view, frame];
            assert!(frame.size.width > 0. && frame.size.height > 0.);
            let children: *mut Object = msg_send![view, subviews];
            let count: usize = msg_send![children, count];
            assert!(count > 0);
            let window: *mut Object = msg_send![class!(NSWindow), alloc];
            let window: *mut Object = msg_send![window,initWithContentRect:frame styleMask:0usize backing:2usize defer:YES];
            let _: () = msg_send![window,setContentView:view];
            // Drive host automation from a different thread, then service the
            // main run loop to exercise the editor refresh and drawing path.
            let address = unit as usize;
            let id = ids[0];
            std::thread::spawn(move || {
                assert_eq!(
                    AudioUnitSetParameter(address as AudioUnit, id, 0, 0, value, 0),
                    0
                );
            })
            .join()
            .unwrap();
            let _: () = msg_send![window, displayIfNeeded];
            let runloop: *mut Object = msg_send![class!(NSRunLoop), currentRunLoop];
            let deadline: *mut Object =
                msg_send![class!(NSDate),dateWithTimeIntervalSinceNow:0.1f64];
            let _: () = msg_send![runloop,runUntilDate:deadline];
            let mut actual = 0.;
            assert_eq!(AudioUnitGetParameter(unit, id, 0, 0, &mut actual), 0);
            assert!((actual - value).abs() < 1e-4);
            let _: () = msg_send![window,setContentView:ptr::null_mut::<Object>()];
            let _: () = msg_send![window, release];
            let _: () = msg_send![inner, drain];
            println!(
                "{name}: {}x{}, {count} embedded view(s)",
                frame.size.width, frame.size.height
            );
        }
        let _: () = msg_send![factory, release];
        CFRelease(info.mCocoaAUViewBundleLocation.cast());
        CFRelease(info.mCocoaAUViewClass[0].cast());
        assert_eq!(AudioComponentInstanceDispose(unit), 0);
    }
}
