use crate::custom_event::RuffleEvent;
use objc2::runtime::{AnyObject, Imp, Sel};
use objc2::{MainThreadMarker, ffi, rc::autoreleasepool, sel};
use objc2_app_kit::{NSApplication, NSEvent, NSEventModifierFlags, NSEventType};
use objc2_foundation::{NSArray, NSPoint, NSURL};
use ruffle_frontend_utils::content::ContentDescriptor;
use std::cell::RefCell;
use std::ffi::{CStr, OsStr};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use winit::event_loop::EventLoopProxy;

#[derive(Default)]
struct OpenDocuments {
    startup_document: Option<ContentDescriptor>,
    event_loop: Option<EventLoopProxy<RuffleEvent>>,
}

thread_local! {
    static OPEN_DOCUMENTS: RefCell<OpenDocuments> = RefCell::default();
}

pub fn install_open_document_handler() {
    let main_thread = MainThreadMarker::new().expect("winit runs on the main thread");
    autoreleasepool(|_| {
        let application = NSApplication::sharedApplication(main_thread);
        let Some(delegate) = application.delegate() else {
            tracing::warn!("Could not install the macOS document handler: no application delegate");
            return;
        };
        let delegate_object: &AnyObject = delegate.as_ref();
        let class = delegate_object.class();
        let handler: extern "C" fn(&AnyObject, Sel, &NSApplication, &NSArray<NSURL>) = open_urls;

        // SAFETY: The selector takes two Objective-C objects and returns void.
        // The function pointer and Objective-C type encoding describe that same ABI.
        let added = unsafe {
            ffi::class_addMethod(
                std::ptr::from_ref(class).cast_mut(),
                sel!(application:openURLs:),
                std::mem::transmute::<_, Imp>(handler),
                c"v@:@@".as_ptr(),
            )
            .as_bool()
        };
        if added {
            // AppKit records the methods the delegate supports when it is assigned.
            application.setDelegate(None);
            application.setDelegate(Some(&delegate));
        } else {
            tracing::warn!("The macOS application delegate already handles document URLs");
        }
    });
}

pub fn take_startup_document(event_loop: EventLoopProxy<RuffleEvent>) -> Option<ContentDescriptor> {
    OPEN_DOCUMENTS.with_borrow_mut(|documents| {
        documents.event_loop = Some(event_loop);
        documents.startup_document.take()
    })
}

extern "C" fn open_urls(
    _delegate: &AnyObject,
    _selector: Sel,
    application: &NSApplication,
    urls: &NSArray<NSURL>,
) {
    // The desktop player has one window. Use the first supported file in the request.
    let Some(content) = urls.iter().find_map(|url| {
        if !url.isFileURL() {
            return None;
        }
        // SAFETY: The file URL provides a null-terminated filesystem representation.
        let bytes = unsafe { CStr::from_ptr(url.fileSystemRepresentation().as_ptr()) }.to_bytes();
        let path = Path::new(OsStr::from_bytes(bytes));
        let extension = path.extension()?;
        if !extension.eq_ignore_ascii_case("swf") {
            return None;
        }
        ContentDescriptor::new_local(path, None)
    }) else {
        return;
    };

    let queued = OPEN_DOCUMENTS.with_borrow_mut(|documents| {
        if let Some(event_loop) = &documents.event_loop {
            tracing::debug!("Received macOS document request for {}", content.url);
            event_loop
                .send_event(RuffleEvent::OpenDocument(content))
                .is_ok()
        } else {
            documents.startup_document = Some(content);
            false
        }
    });
    if queued {
        // The proxy wakes the CFRunLoop. Posting an event also wakes AppKit's
        // event wait when it received the document through an Apple event.
        if let Some(wake) = NSEvent::otherEventWithType_location_modifierFlags_timestamp_windowNumber_context_subtype_data1_data2(
            NSEventType::ApplicationDefined,
            NSPoint::new(0.0, 0.0),
            NSEventModifierFlags::empty(),
            0.0,
            0,
            None,
            0,
            0,
            0,
        ) {
            application.postEvent_atStart(&wake, false);
        }
    }
}
