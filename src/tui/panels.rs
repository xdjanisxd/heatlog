use super::{DetailRow, app_table_lines, clean_line, fit_display};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Panel {
    Help,
    Rows,
    Detail,
}

const HELP: &[&str] = &[
    "Navigation",
    "  Left/Right or h/l       Previous/next interval",
    "  PgUp/PgDn               Move one page",
    "  Home/End                First loaded/latest interval",
    "  g                       Go to a time",
    "  Space                   Follow or pause live updates",
    "",
    "Charts and rows",
    "  0                       Focus overview",
    "  1                       Focus CPU",
    "  2                       Focus RAM",
    "  3                       Focus disk",
    "  4                       Focus network",
    "  n / N                   Next/previous peak",
    "  Enter                   Select a row, then Enter for details",
    "  p                       Switch applications/processes",
    "  s / r                   Change sort / reverse sort",
    "  j / k or Up/Down        Move through rows",
    "  /                       Search and pin an application",
    "  u                       Unpin the application",
    "  + / -                   Zoom in/out",
    "  a                       Toggle CPU/RAM chart scale",
    "  o                       Reset report scrolling",
    "",
    "Panels",
    "  Esc                     Close this panel",
    "  ?                       Show this help",
    "  q                       Quit Heatlog",
];

pub(super) fn max_help_scroll(height: usize) -> usize {
    HELP.len().saturating_sub(height.saturating_sub(2))
}

pub(super) fn lines(
    panel: Panel,
    rows: &[DetailRow],
    by_process: bool,
    cursor: usize,
    size: (usize, usize),
) -> Vec<String> {
    let (width, height) = size;
    if height == 0 {
        return Vec::new();
    }
    let content_height = height.saturating_sub(2);
    let title = match panel {
        Panel::Help => "Help",
        Panel::Rows if by_process => "Processes",
        Panel::Rows => "Applications",
        Panel::Detail if by_process => "Selected process",
        Panel::Detail => "Selected application",
    };
    let title = fit_display(&format!(" Heatlog · {title}"), width);
    let mut output = vec![format!("\x1b[1;36m{title}\x1b[0m")];
    match panel {
        Panel::Help => {
            let start = cursor.min(max_help_scroll(height));
            output.extend(HELP.iter().skip(start).take(content_height).map(|line| {
                let text = fit_display(line, width);
                if line.is_empty() || line.starts_with(' ') {
                    text
                } else {
                    format!("\x1b[1;36m{text}\x1b[0m")
                }
            }));
        }
        Panel::Rows => {
            let visible_rows = content_height.saturating_sub(1);
            let first_row = if visible_rows == 0 {
                0
            } else {
                cursor
                    .saturating_sub(visible_rows.saturating_sub(1))
                    .min(rows.len().saturating_sub(visible_rows))
            };
            let end_row = rows.len().min(first_row.saturating_add(visible_rows));
            let visible = rows.get(first_row..end_row).unwrap_or_default();
            let table = app_table_lines(visible, by_process, width);
            if let Some(header) = table.first() {
                output.push(fit_display(&clean_line(header), width));
            }
            for (offset, line) in table.iter().skip(1).enumerate() {
                let index = first_row + offset;
                let line = fit_display(&clean_line(line), width);
                if index == cursor {
                    output.push(format!("\x1b[7m{line}\x1b[0m"));
                } else {
                    output.push(line);
                }
            }
            if rows.is_empty() && output.len() < content_height + 1 {
                output.push("No rows in this interval.".into());
            }
        }
        Panel::Detail => {
            if let Some(row) = rows.get(cursor) {
                let identity = clean_line(&row.name);
                if !by_process && identity.starts_with('/') {
                    output.push(fit_display(
                        &format!("Name       {}", super::fit_name(&identity, width, false)),
                        width,
                    ));
                    output.push(fit_display(&format!("Executable {identity}"), width));
                } else {
                    output.push(fit_display(
                        &format!(
                            "{}{}",
                            if by_process {
                                "Process    "
                            } else {
                                "Name       "
                            },
                            identity
                        ),
                        width,
                    ));
                }
                let values = [
                    format!(
                        "CPU        {}{}",
                        row.cpu_percent_points
                            .map_or_else(|| "—".into(), |value| format!("{value:.2} pp")),
                        if row.cpu_partial { "*" } else { "" }
                    ),
                    format!("RAM        {}", super::format_size(row.ram_bytes, width)),
                    format!(
                        "Disk read  {}",
                        super::format_rate_cell(
                            row.disk_read_bytes_per_sec,
                            row.read_partial,
                            width,
                        )
                    ),
                    format!(
                        "Disk write {}",
                        super::format_rate_cell(
                            row.disk_write_bytes_per_sec,
                            row.write_partial,
                            width,
                        )
                    ),
                ];
                output.extend(
                    values
                        .iter()
                        .take(content_height)
                        .map(|line| fit_display(line, width)),
                );
            } else {
                output.push("No row selected.".into());
            }
        }
    }
    output.resize(height.saturating_sub(1), String::new());
    let footer = match panel {
        Panel::Help => " ↑/↓ scroll  Esc close  q quit",
        Panel::Rows => " ↑/↓ select  Enter details  Esc close",
        Panel::Detail => " Esc back   * partial",
    };
    output.push(fit_display(footer, width));
    output
}

#[cfg(test)]
mod tests {
    use super::{Panel, lines, max_help_scroll};
    use crate::query::DetailRow;

    fn row(name: &str) -> DetailRow {
        DetailRow {
            cpu_percent_points: Some(12.5),
            cpu_partial: false,
            ram_bytes: 2 * 1024 * 1024,
            name: name.into(),
            disk_read_bytes_per_sec: Some(1024.0),
            disk_write_bytes_per_sec: None,
            read_partial: false,
            write_partial: true,
        }
    }

    #[test]
    fn panels_fit_requested_height_and_width() {
        for panel in [Panel::Help, Panel::Rows, Panel::Detail] {
            let rendered = lines(panel, &[row("worker")], false, 0, (40, 8));
            assert_eq!(rendered.len(), 8);
            assert!(rendered.iter().all(|line| {
                let visible = line
                    .replace("\x1b[1;36m", "")
                    .replace("\x1b[7m", "")
                    .replace("\x1b[0m", "");
                unicode_width::UnicodeWidthStr::width(visible.as_str()) <= 40
            }));
        }
    }

    #[test]
    fn help_scroll_is_clamped_to_content() {
        assert_eq!(max_help_scroll(100), 0);
        assert!(max_help_scroll(6) > 0);
        let rendered = lines(Panel::Help, &[], false, usize::MAX, (80, 6));
        assert!(rendered.iter().any(|line| line.contains("q quit")));
    }

    #[test]
    fn detail_panel_shows_selected_resource_fields() {
        let rendered = lines(
            Panel::Detail,
            &[row("PID 42  worker  /usr/bin/worker")],
            true,
            0,
            (80, 12),
        );
        let text = rendered.join("\n");
        assert!(text.contains("Selected process"));
        assert!(text.contains("PID 42  worker  /usr/bin/worker"));
        assert!(text.contains("12.50 pp"));
        assert!(text.contains("2.0 MiB"));
        assert!(text.contains("Disk read  1.0 KiB/s"));
        assert!(text.contains("Disk write —"));
    }
}
