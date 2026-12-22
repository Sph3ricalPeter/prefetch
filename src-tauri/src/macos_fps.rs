//! WKWebView renders pages at ~60fps even on 120Hz ProMotion displays, and has no
//! public switch for it. Turn the cap off through the private feature-flag API that
//! backs Safari's "Prefer Page Rendering Updates near 60fps" setting.
//!
//! Private API: every selector is checked first, so if Apple removes it we log and
//! stay at 60fps instead of crashing.

use std::ffi::c_void;

use objc2::rc::Retained;
use objc2::runtime::{AnyClass, AnyObject};
use objc2::{msg_send, sel};
use objc2_foundation::{NSArray, NSString};

const FEATURE_KEY: &str = "PreferPageRenderingUpdatesNear60FPSEnabled";

/// # Safety
/// `webview` must point to a live `WKWebView`. Call on the main thread.
pub unsafe fn unlock(webview: *mut c_void) {
    match try_unlock(webview.cast()) {
        Ok(()) => tracing::info!("webview 60fps cap disabled"),
        Err(reason) => tracing::warn!("webview stays capped at 60fps: {reason}"),
    }
}

unsafe fn try_unlock(webview: *mut AnyObject) -> Result<(), &'static str> {
    let webview = webview.as_ref().ok_or("no webview")?;
    let class = AnyClass::get(c"WKPreferences").ok_or("WKPreferences not found")?;
    if !class.metaclass().responds_to(sel!(_features))
        || !class.responds_to(sel!(_setEnabled:forFeature:))
    {
        return Err("feature-flag API unavailable");
    }

    let features: Option<Retained<NSArray<AnyObject>>> = msg_send![class, _features];
    for feature in features.ok_or("no feature list")?.iter() {
        if !feature.class().responds_to(sel!(key)) {
            continue;
        }
        let key: Option<Retained<NSString>> = msg_send![&*feature, key];
        if key.is_some_and(|k| k.to_string() == FEATURE_KEY) {
            let config: Retained<AnyObject> = msg_send![webview, configuration];
            let preferences: Retained<AnyObject> = msg_send![&*config, preferences];
            let _: () = msg_send![&*preferences, _setEnabled: false, forFeature: &*feature];
            return Ok(());
        }
    }
    Err("feature flag not found")
}
