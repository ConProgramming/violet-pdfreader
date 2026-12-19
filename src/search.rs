use reader_core::{Document, Query, SearchOptions, TextMatch};

pub(crate) const MAX_MATCHES: usize = 256;

/// A retained text-index offset, with no page text or highlight geometry attached.
#[derive(Clone, Copy)]
pub(crate) struct LocatedMatch {
    pub page: usize,
    pub offset: TextMatch,
}

/// Cooperative search: each advance interprets at most one page. The reader can
/// process input, pause on focus loss, or discard this task between pages.
pub(crate) struct SearchTask {
    query: Query,
    pub scanned: usize,
    pub matches: Vec<LocatedMatch>,
    pub capped: bool,
}

impl SearchTask {
    pub fn new(text: &str) -> reader_core::Result<Self> {
        Ok(Self {
            query: Query::new(text, SearchOptions::default())?,
            scanned: 0,
            matches: Vec::new(),
            capped: false,
        })
    }

    /// Returns true when the entire document was searched or an additional
    /// match beyond the retained limit was found.
    pub fn advance(&mut self, document: &Document) -> reader_core::Result<bool> {
        if self.capped || self.scanned == document.page_count() { return Ok(true); }
        let page = self.scanned;
        let remaining = MAX_MATCHES - self.matches.len();
        let (count, offsets) = document.find_on_page(page, &self.query, remaining)?;
        self.capped = count > offsets.len();
        self.matches.extend(offsets.into_iter().map(|offset| LocatedMatch { page, offset }));
        self.scanned += 1;
        Ok(self.capped || self.scanned == document.page_count())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fmt::Write;

    #[test]
    fn searches_one_page_then_resolves_only_the_selected_match() -> reader_core::Result<()> {
        let doc = Document::from_bytes(include_bytes!("../fixtures/quarterly-brief.pdf").to_vec(), None)?;
        let mut task = SearchTask::new("efficiency")?;
        assert!(!task.advance(&doc)?);
        assert_eq!(task.scanned, 1);
        assert_eq!(task.matches.len(), 1);
        assert!(task.advance(&doc)?);
        assert_eq!(task.scanned, 2);
        assert_eq!(task.matches.len(), 3);
        assert!(!task.capped);
        let last = task.matches.last().unwrap();
        assert_eq!(last.page, 1);
        let highlights = doc.resolve_matches(last.page, &[last.offset])?;
        assert_eq!(highlights.len(), 1);
        assert!(!highlights[0].rects.is_empty());

        // Discarding an ongoing task is equivalent to cancellation. A new
        // search starts independently, with no offsets from its predecessor.
        let mut cancelled = SearchTask::new("efficiency")?;
        assert!(!cancelled.advance(&doc)?);
        drop(cancelled);
        let mut next = SearchTask::new("unmatched-fixture-term")?;
        assert!(!next.advance(&doc)?);
        assert!(next.advance(&doc)?);
        assert!(next.matches.is_empty());
        Ok(())
    }

    #[test]
    fn distinguishes_exact_limit_from_truncated_results_across_pages() -> reader_core::Result<()> {
        for (counts, capped) in [(&[128, 128][..], false), (&[128, 128, 1][..], true), (&[257][..], true)] {
            let document = Document::from_bytes(many_matches_pdf(counts), None)?;
            let mut search = SearchTask::new("needle")?;
            while !search.advance(&document)? {}
            assert_eq!(search.matches.len(), MAX_MATCHES);
            assert_eq!(search.capped, capped);
            assert_eq!(search.scanned, counts.len());
        }
        Ok(())
    }

    fn many_matches_pdf(counts: &[usize]) -> Vec<u8> {
        // Genuine in-memory PDF with short, visible rows of repeated text.
        let pages = (0..counts.len()).map(|i| format!("{} 0 R", 4 + i * 2)).collect::<Vec<_>>().join(" ");
        let mut objects = vec![
            "<< /Type /Catalog /Pages 2 0 R >>".into(),
            format!("<< /Type /Pages /Count {} /Kids [{pages}] >>", counts.len()),
            "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".into(),
        ];
        for (i, &count) in counts.iter().enumerate() {
            let stream_id = 5 + i * 2;
            objects.push(format!("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 3 0 R >> >> /Contents {stream_id} 0 R >>"));
            let mut stream = String::new();
            for (row, start) in (0..count).step_by(16).enumerate() {
                let words = "needle ".repeat((count - start).min(16));
                writeln!(stream, "BT /F1 9 Tf 20 {} Td ({words}) Tj ET", 750 - row * 20).unwrap();
            }
            objects.push(format!("<< /Length {} >>\nstream\n{stream}endstream", stream.len()));
        }
        let mut pdf = String::from("%PDF-1.7\n");
        let mut offsets = Vec::new();
        for (i, object) in objects.iter().enumerate() {
            offsets.push(pdf.len());
            writeln!(pdf, "{} 0 obj\n{object}\nendobj", i + 1).unwrap();
        }
        let xref = pdf.len();
        writeln!(pdf, "xref\n0 {}\n0000000000 65535 f ", offsets.len() + 1).unwrap();
        for offset in &offsets { writeln!(pdf, "{offset:010} 00000 n ").unwrap(); }
        writeln!(pdf, "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF", offsets.len() + 1).unwrap();
        pdf.into_bytes()
    }
}
