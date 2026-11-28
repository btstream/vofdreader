//! Raw XDG portal print wire values.
//!
//! ashpd 0.13's typed `Settings` is too strict for the current backends: KDE
//! 6.8.3 sends `use-color`/`collate`/`reverse` as `"yes"`/`"no"` while ashpd's
//! `string_bool` only accepts `"true"`/`"false"`, and KDE's
//! `output-file-format` is lowercase `"pdf"` while the enum expects `"PDF"`.
//! Deserializing the whole struct therefore fails even though we only need
//! `print-pages`, `page-ranges`, `page-set`, `output-uri` and `token`.
//!
//! These helpers build and read the `a{sv}` maps directly. They deliberately
//! ignore unrelated values, including both KDE `yes`/`no` and GTK
//! `true`/`false`, so a backend spelling difference cannot reject the job.

use std::collections::HashMap;

use ashpd::desktop::print::{PageSet, PrintPages};
use ashpd::zvariant::{OwnedValue, Value};

use super::PreparedPrint;
use super::PrintFailure;

/// Dictionary we send to the portal (`a{sv}`).
pub(crate) type WireDict = HashMap<String, Value<'static>>;
/// Dictionary returned by the portal (`a{sv}`).
pub(crate) type OwnedWireDict = HashMap<String, OwnedValue>;

pub(crate) fn prepare_options(version: u32, token: &str) -> WireDict {
    let mut options = WireDict::new();
    options.insert("handle_token".into(), Value::from(token.to_string()));
    options.insert("modal".into(), Value::from(true));
    if version >= 2 {
        options.insert("accept_label".into(), Value::from("打印"));
    }
    if version >= 3 {
        // The portal requires the lowercase format name; typed ashpd would
        // serialize `PDF`, which the destination rejects.
        options.insert(
            "supported_output_file_formats".into(),
            Value::from(vec!["pdf"]),
        );
    }
    if version >= 4 {
        options.insert("has_current_page".into(), Value::from(true));
        options.insert("has_selected_pages".into(), Value::from(false));
    }
    options
}

pub(crate) fn print_options(version: u32, print_token: u32, token: &str) -> WireDict {
    let mut options = WireDict::new();
    options.insert("handle_token".into(), Value::from(token.to_string()));
    options.insert("modal".into(), Value::from(true));
    options.insert("token".into(), Value::from(print_token));
    if version >= 3 {
        options.insert(
            "supported_output_file_formats".into(),
            Value::from(vec!["pdf"]),
        );
    }
    options
}

/// Parses the successful `PreparePrint` response dictionary.
pub(crate) fn parse_prepare_results(
    mut results: OwnedWireDict,
) -> Result<(u32, PreparedPrint), PrintFailure> {
    let token = results
        .remove("token")
        .ok_or_else(|| wire_error("PreparePrint 响应缺少 token"))?;
    let token =
        u32::try_from(token).map_err(|_| wire_error("PreparePrint 响应的 token 不是 u32"))?;

    let mut settings = match results.remove("settings") {
        Some(settings) => OwnedWireDict::try_from(settings)
            .map_err(|_| wire_error("PreparePrint 的 settings 不是 a{sv}"))?,
        None => OwnedWireDict::new(),
    };

    let print_pages = parse_print_pages(take_string(&mut settings, "print-pages")?)?;
    let page_ranges = take_string(&mut settings, "page-ranges")?;
    let page_set = parse_page_set(take_string(&mut settings, "page-set")?)?;
    let file_output = take_string(&mut settings, "output-uri")?.is_some_and(|uri| !uri.is_empty());

    // `use-color`, `collate`, `reverse` and all other returned settings are
    // intentionally not decoded: they are either applied by the portal backend
    // through the token or not implemented upstream.
    Ok((
        token,
        PreparedPrint {
            print_pages,
            page_ranges,
            page_set,
            file_output,
        },
    ))
}

fn parse_print_pages(value: Option<String>) -> Result<Option<PrintPages>, PrintFailure> {
    value
        .map(|value| match value.to_ascii_lowercase().as_str() {
            "all" => Ok(PrintPages::All),
            "selection" => Ok(PrintPages::Selection),
            "current" => Ok(PrintPages::Current),
            "ranges" => Ok(PrintPages::Ranges),
            _ => Err(wire_error(format!("未知的 print-pages 值：{value}"))),
        })
        .transpose()
}

fn parse_page_set(value: Option<String>) -> Result<Option<PageSet>, PrintFailure> {
    value
        .map(|value| match value.to_ascii_lowercase().as_str() {
            "all" => Ok(PageSet::All),
            "even" => Ok(PageSet::Even),
            "odd" => Ok(PageSet::Odd),
            _ => Err(wire_error(format!("未知的 page-set 值：{value}"))),
        })
        .transpose()
}

fn take_string(settings: &mut OwnedWireDict, key: &str) -> Result<Option<String>, PrintFailure> {
    match settings.remove(key) {
        Some(value) => <&str>::try_from(&value)
            .map(|value| Some(value.to_string()))
            .map_err(|_| wire_error(format!("打印设置 {key} 不是字符串"))),
        None => Ok(None),
    }
}

pub(crate) fn wire_error(message: impl Into<String>) -> PrintFailure {
    PrintFailure::Protocol(message.into())
}

pub(crate) const PORTAL_PRINT_INTERFACE: &str = "org.freedesktop.portal.Print";
