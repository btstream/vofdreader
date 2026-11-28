use std::io::Write;
use std::process::Command;

#[derive(Default)]
pub(crate) struct Printers {
    pub(crate) queues: Vec<String>,
    pub(crate) default: Option<String>,
}

impl Printers {
    pub(crate) fn discover() -> Result<Self, String> {
        let output = Command::new("lpstat")
            .args(["-d", "-a"])
            .env("LC_ALL", "C")
            .output()
            .map_err(|error| format!("无法运行 lpstat：{error}"))?;
        let mut printers = Self::parse(&String::from_utf8_lossy(&output.stdout));
        if !output.status.success() && printers.queues.is_empty() && printers.default.is_none() {
            let error = String::from_utf8_lossy(&output.stderr);
            return Err(if error.trim().is_empty() {
                format!("lpstat 返回 {}", output.status)
            } else {
                error.trim().to_string()
            });
        }
        if let Some(default) = &printers.default
            && !printers.queues.contains(default)
        {
            printers.queues.insert(0, default.clone());
        }
        Ok(printers)
    }

    fn parse(output: &str) -> Self {
        let mut printers = Self::default();
        for line in output.lines() {
            if let Some(name) = line.strip_prefix("system default destination: ") {
                printers.default = Some(name.to_string());
            } else if let Some((name, status)) = line.split_once(' ')
                && status.starts_with("accepting requests since ")
            {
                printers.queues.push(name.to_string());
            }
        }
        printers
    }
}

#[derive(Clone, Copy, Default)]
pub(crate) enum Paper {
    #[default]
    PrinterDefault,
    A4,
    A5,
    Letter,
    Legal,
}

impl Paper {
    pub(crate) const CHOICES: [Self; 5] = [
        Self::PrinterDefault,
        Self::A4,
        Self::A5,
        Self::Letter,
        Self::Legal,
    ];

    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::PrinterDefault => "打印机默认",
            Self::A4 => "A4",
            Self::A5 => "A5",
            Self::Letter => "Letter",
            Self::Legal => "Legal",
        }
    }
}

pub(crate) fn selected_pages(spec: &str, page_count: usize) -> Result<Vec<usize>, String> {
    if spec.trim().is_empty() {
        return Ok((0..page_count).collect());
    }
    let mut pages = vec![false; page_count];
    for part in spec.split([',', '，']) {
        let parse = |value: &str| {
            value
                .trim()
                .parse::<usize>()
                .ok()
                .filter(|&page| (1..=page_count).contains(&page))
        };
        let (start, end) = part.split_once('-').unwrap_or((part, part));
        let (Some(start), Some(end)) = (parse(start), parse(end)) else {
            return Err(format!("请输入 1–{page_count} 内的页码，例如 1,3-5"));
        };
        if start > end {
            return Err(format!("页码范围起始页不能大于结束页：{part}"));
        }
        pages[start - 1..end].fill(true);
    }
    Ok(pages
        .iter()
        .enumerate()
        .filter_map(|(i, &page)| page.then_some(i))
        .collect())
}

pub(crate) fn submit(
    printer: &str,
    title: &str,
    copies: u16,
    paper: Paper,
    pdf: &[u8],
) -> Result<(), String> {
    let mut file = tempfile::NamedTempFile::new().map_err(|error| error.to_string())?;
    file.write_all(pdf).map_err(|error| error.to_string())?;
    let mut command = Command::new("lp");
    command.args(["-d", printer, "-t", title, "-n", &copies.to_string()]);
    if !matches!(paper, Paper::PrinterDefault) {
        command.args(["-o", &format!("media={}", paper.label())]);
    }
    let output = command
        .arg("--")
        .arg(file.path())
        .output()
        .map_err(|error| error.to_string())?;
    if !output.status.success() {
        let error = String::from_utf8_lossy(&output.stderr);
        return Err(if error.trim().is_empty() {
            format!("lp 返回 {}", output.status)
        } else {
            error.trim().to_string()
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discovers_default_without_picking_an_arbitrary_queue() {
        let queues = "PDF accepting requests since today\nOffice accepting requests since today\nClosed not accepting requests since today\n";
        let printers = Printers::parse(&format!("system default destination: Office\n{queues}"));
        assert_eq!(printers.default.as_deref(), Some("Office"));
        assert_eq!(printers.queues, ["PDF", "Office"]);
        let printers = Printers::parse(&format!("no system default destination\n{queues}"));
        assert_eq!(printers.default, None);
    }

    #[test]
    fn validates_and_deduplicates_one_based_pages() {
        assert_eq!(selected_pages("4，1,2-4", 5).unwrap(), [0, 1, 2, 3]);
        assert_eq!(selected_pages("", 2).unwrap(), [0, 1]);
        for spec in ["0", "6", "4-2", "1,,2"] {
            assert!(selected_pages(spec, 5).is_err());
        }
    }
}
