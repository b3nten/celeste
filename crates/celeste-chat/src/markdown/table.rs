use pulldown_cmark::Alignment;
use ratatui::{
    style::{Style, Stylize},
    text::Line,
};
use unicode_width::UnicodeWidthStr;

use super::{Prefix, Row, dim, ink};

pub(super) fn render(
    lines: &mut Vec<Line<'static>>,
    width: usize,
    prefix: &mut Prefix,
    columns: &[Alignment],
    cells: &mut [Row],
) {
    // pulldown-cmark pads short rows and discards excess cells.
    let count = columns.len();
    let Some(widths) = column_widths(cells, count, prefix.available(width)) else {
        stacked(lines, width, prefix, count, cells);
        return;
    };

    let border = |left: char, joint: char, right: char| {
        let mut text = String::from(left);
        for (index, size) in widths.iter().enumerate() {
            if index > 0 {
                text.push(joint);
            }
            text.push_str(&"─".repeat(size + 2));
        }
        text.push(right);
        text.fg(dim())
    };
    for (index, row) in cells.chunks_mut(count).enumerate() {
        let mut rule = prefix.line(width);
        rule.push_span(if index == 0 {
            border('┌', '┬', '┐')
        } else {
            border('├', '┼', '┤')
        });
        lines.push(rule);

        let mut wrapped = Vec::with_capacity(count);
        let mut height = 1;
        for (cell, &size) in row.iter_mut().zip(&widths) {
            let mut parts = Vec::new();
            cell.flush(&mut parts, size, &mut Prefix::default());
            height = height.max(parts.len());
            wrapped.push(parts.into_iter());
        }
        for _ in 0..height {
            let mut line = prefix.line(width);
            line.push_span("│".fg(dim()));
            for ((parts, &size), alignment) in wrapped.iter_mut().zip(&widths).zip(columns) {
                let part = parts.next().unwrap_or_default();
                let space = size.saturating_sub(part.width());
                let left = match alignment {
                    Alignment::Right => space,
                    Alignment::Center => space / 2,
                    _ => 0,
                };
                line.push_span(" ".repeat(1 + left));
                line.spans.extend(part.spans);
                line.push_span(" ".repeat(1 + space - left));
                line.push_span("│".fg(dim()));
            }
            lines.push(line);
        }
    }
    let mut rule = prefix.line(width);
    rule.push_span(border('└', '┴', '┘'));
    lines.push(rule);
}

fn column_widths(cells: &[Row], count: usize, available: usize) -> Option<Vec<usize>> {
    // One leading border, then two spaces and a divider per column.
    let mut remaining = available.checked_sub(1 + 3 * count)?;
    let mut widths = vec![1; count];
    for row in cells.chunks(count) {
        for (size, cell) in widths.iter_mut().zip(row) {
            *size = (*size).max(cell.text.width());
        }
    }
    // Fit short columns first, then share the rest between the longer ones.
    // Stack rather than squeezing prose into strips of fewer than ten cells.
    let mut order: Vec<_> = (0..count).collect();
    order.sort_unstable_by_key(|&i| widths[i]);
    for (index, column) in order.into_iter().enumerate() {
        let share = remaining / (count - index);
        if share < widths[column].min(10) {
            return None;
        }
        widths[column] = widths[column].min(share);
        remaining -= widths[column];
    }
    Some(widths)
}

fn stacked(
    lines: &mut Vec<Line<'static>>,
    width: usize,
    prefix: &mut Prefix,
    count: usize,
    cells: &mut [Row],
) {
    let (headers, body) = cells.split_at_mut(count);
    for (i, header) in headers.iter_mut().enumerate() {
        if header.text.is_empty() {
            header.push(&format!("Column {}", i + 1), Style::new().fg(ink()).bold());
        }
        if body.is_empty() {
            header.flush(lines, width, prefix);
        }
    }
    let mut field = Row::default();
    for (index, row) in body.chunks(count).enumerate() {
        if index > 0 {
            lines.push(prefix.line(width));
        }
        for (header, cell) in headers.iter().zip(row) {
            field.append(header);
            field.push(
                if cell.text.is_empty() { ":" } else { ": " },
                Style::new().fg(dim()),
            );
            field.append(cell);
            field.flush(lines, width, prefix);
        }
    }
}
