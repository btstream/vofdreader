use ashpd::desktop::print::{PageSet, PrintPages};
use ashpd::zvariant::{OwnedValue, Value};

use super::wire::{OwnedWireDict, parse_prepare_results, prepare_options, print_options};

fn owned_settings(pairs: &[(&str, Value<'static>)]) -> OwnedWireDict {
    pairs
        .iter()
        .map(|(key, value)| {
            (
                (*key).to_string(),
                OwnedValue::try_from(value.clone()).expect("owned setting"),
            )
        })
        .collect()
}

fn prepare_response(settings: OwnedWireDict, token: u32) -> OwnedWireDict {
    let mut results = OwnedWireDict::new();
    results.insert("settings".to_string(), OwnedValue::from(settings));
    results.insert("token".to_string(), OwnedValue::from(token));
    results
}

#[test]
fn kde_yes_no_and_lowercase_pdf_are_accepted_without_typed_settings() {
    let settings = owned_settings(&[
        ("print-pages", Value::from("ranges")),
        ("page-ranges", Value::from("0-2,4")),
        ("page-set", Value::from("all")),
        // These are the values that break ashpd 0.13's typed string_bool.
        ("use-color", Value::from("yes")),
        ("collate", Value::from("yes")),
        ("reverse", Value::from("no")),
        ("n-copies", Value::from("2")),
        ("resolution", Value::from("600")),
        // KDE emits lowercase; the typed enum expects uppercase PDF.
        ("output-file-format", Value::from("pdf")),
        ("output-uri", Value::from("file:///tmp/vofdreader-kde.pdf")),
    ]);

    let (token, prepared) = parse_prepare_results(prepare_response(settings, 1234)).unwrap();

    assert_eq!(token, 1234);
    assert_eq!(prepared.print_pages, Some(PrintPages::Ranges));
    assert_eq!(prepared.page_ranges.as_deref(), Some("0-2,4"));
    assert_eq!(prepared.page_set, Some(PageSet::All));
    assert!(prepared.file_output);
}

#[test]
fn gtk_true_false_and_lowercase_pdf_are_accepted() {
    let settings = owned_settings(&[
        ("print-pages", Value::from("ranges")),
        ("page-ranges", Value::from("0-1")),
        ("page-set", Value::from("all")),
        ("use-color", Value::from("true")),
        ("collate", Value::from("false")),
        ("reverse", Value::from("false")),
        ("n-copies", Value::from("1")),
        ("output-file-format", Value::from("pdf")),
        ("output-uri", Value::from("file:///tmp/vofdreader-gtk.pdf")),
    ]);

    let (token, prepared) = parse_prepare_results(prepare_response(settings, 77)).unwrap();

    assert_eq!(token, 77);
    assert_eq!(prepared.print_pages, Some(PrintPages::Ranges));
    assert_eq!(prepared.page_ranges.as_deref(), Some("0-1"));
    assert_eq!(prepared.page_set, Some(PageSet::All));
    assert!(prepared.file_output);
}

#[test]
fn lowercase_pdf_format_alone_does_not_mark_file_output() {
    let settings = owned_settings(&[
        ("print-pages", Value::from("all")),
        ("output-file-format", Value::from("pdf")),
    ]);
    let (_, prepared) = parse_prepare_results(prepare_response(settings, 9)).unwrap();
    assert!(!prepared.file_output);
}

#[test]
fn request_dicts_send_lowercase_pdf_and_wire_bools() {
    let token = "vofd_test_prepare";
    let mut prepare = prepare_options(4, token);
    assert_eq!(
        match prepare.get("handle_token") {
            Some(Value::Str(value)) => value.as_str(),
            other => panic!("unexpected handle_token: {other:?}"),
        },
        token.to_string()
    );
    assert!(matches!(
        prepare.get("has_current_page"),
        Some(Value::Bool(true))
    ));
    assert!(matches!(
        prepare.get("has_selected_pages"),
        Some(Value::Bool(false))
    ));
    assert_eq!(
        prepare
            .get("supported_output_file_formats")
            .map(|value| value.value_signature().to_string()),
        Some("as".to_string())
    );
    let formats = match prepare.remove("supported_output_file_formats") {
        Some(Value::Array(array)) => Vec::<String>::try_from(array).unwrap(),
        other => panic!("unexpected formats: {other:?}"),
    };
    assert_eq!(formats, vec!["pdf".to_string()]);
    assert_eq!(
        prepare.get("accept_label").and_then(|v| match v {
            Value::Str(value) => Some(value.as_str()),
            _ => None,
        }),
        Some("打印")
    );

    let print_token = "vofd_test_print";
    let mut print = print_options(4, 42, print_token);
    assert_eq!(
        match print.get("handle_token") {
            Some(Value::Str(value)) => value.as_str(),
            other => panic!("unexpected print handle_token: {other:?}"),
        },
        print_token.to_string()
    );
    assert!(matches!(print.get("token"), Some(Value::U32(42))));
    assert_eq!(
        print
            .get("supported_output_file_formats")
            .map(|value| value.value_signature().to_string()),
        Some("as".to_string())
    );
    let formats = match print.remove("supported_output_file_formats") {
        Some(Value::Array(array)) => Vec::<String>::try_from(array).unwrap(),
        other => panic!("unexpected print formats: {other:?}"),
    };
    assert_eq!(formats, vec!["pdf".to_string()]);
}
