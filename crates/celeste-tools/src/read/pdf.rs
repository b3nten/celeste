use super::{Args, render};
use celeste_core::{Attachment, CancelToken, ToolError, ToolOutput};
use lopdf::{Document, LoadOptions};

const MAX_BYTES: usize = 3 * 1024 * 1024;
const MAX_PAGES: usize = 32;
const MAX_DECOMPRESSED: usize = 8 * 1024 * 1024;

pub(super) fn load(
    bytes: Vec<u8>,
    args: &Args,
    native: bool,
    cancel: &CancelToken,
) -> Result<ToolOutput, ToolError> {
    if bytes.len() > MAX_BYTES {
        return Err(ToolError::failed(
            "PDF exceeds 3 MiB; split it into smaller documents",
        ));
    }
    let doc = Document::load_mem_with_options(
        &bytes,
        LoadOptions::with_max_decompressed_size(MAX_DECOMPRESSED),
    )
    .map_err(|e| ToolError::failed(format!("cannot read PDF: {e}")))?;
    if doc.is_encrypted() || doc.trailer.has(b"Encrypt") {
        return Err(ToolError::failed("encrypted PDFs are not supported"));
    }
    let count = doc.page_iter().take(MAX_PAGES + 1).count();
    if count == 0 || count > MAX_PAGES {
        return Err(ToolError::failed("expected a PDF with 1 to 32 pages"));
    }
    if cancel.is_cancelled() {
        return Err(ToolError::Cancelled);
    }
    if native && args.offset.is_none() && args.limit.is_none() {
        let mut file = Attachment::new(&args.path, "application/pdf", bytes);
        file.pages = Some(count as u32);
        let mut out = ToolOutput::text(format!(
            "[document: {}, PDF, {count} pages, {} bytes]",
            args.path,
            file.data.len()
        ));
        out.annotation = Some(format!("PDF · {count} pages"));
        out.attachments.push(file);
        return Ok(out);
    }
    let pages: Vec<_> = (1..=count as u32).collect();
    let text = doc
        .extract_text_with_limit(&pages, MAX_DECOMPRESSED)
        .map_err(|e| ToolError::failed(format!("cannot extract PDF text: {e}")))?;
    if text.trim().is_empty() {
        return Err(ToolError::failed(
            "PDF has no extractable text; use a PDF-capable model or OCR",
        ));
    }
    let mut out = render(&text, args, cancel)?;
    out.text
        .insert_str(0, "[PDF text only; images and layout omitted]\n");
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Read, args::testing::Fixture};
    use celeste_core::InputCapabilities;
    use lopdf::{Stream, dictionary};
    use serde_json::json;

    fn pdf() -> Vec<u8> {
        let mut doc = Document::with_version("1.5");
        let pages = doc.new_object_id();
        let font =
            doc.add_object(dictionary! {"Type"=>"Font","Subtype"=>"Type1","BaseFont"=>"Helvetica"});
        let contents = doc.add_object(Stream::new(
            dictionary! {},
            b"BT /F1 12 Tf 10 20 Td (Celeste document) Tj ET".to_vec(),
        ));
        let page=doc.add_object(dictionary!{
            "Type"=>"Page", "Parent"=>pages, "MediaBox"=>vec![0.into(),0.into(),200.into(),200.into()],
            "Resources"=>dictionary!{"Font"=>dictionary!{"F1"=>font}},"Contents"=>contents,
        });
        doc.objects.insert(
            pages,
            dictionary! {"Type"=>"Pages","Count"=>1,"Kids"=>vec![page.into()]}.into(),
        );
        let root = doc.add_object(dictionary! {"Type"=>"Catalog","Pages"=>pages});
        doc.trailer.set("Root", root);
        let mut bytes = vec![];
        doc.save_to(&mut bytes).unwrap();
        bytes
    }

    #[tokio::test]
    async fn detects_pdf_by_content_and_extracts_text_for_text_models() {
        let mut fx = Fixture::new(Read::new);
        let bytes = pdf();
        std::fs::write(fx.path("paper"), &bytes).unwrap();
        let out = fx.output(json!({"path":"paper"})).await.unwrap();
        assert_eq!(out.attachments[0].data, bytes);
        assert_eq!(out.attachments[0].pages, Some(1));
        assert_eq!(out.attachments[0].media_type, "application/pdf");
        fx.ctx.input = Some(InputCapabilities::TEXT);
        let out = fx.output(json!({"path":"paper"})).await.unwrap();
        assert!(out.attachments.is_empty());
        assert!(out.text.contains("Celeste document"), "{}", out.text);
        assert!(out.text.contains("text only"));
    }

    #[tokio::test]
    async fn malformed_and_oversized_documents_never_enter_history() {
        let fx = Fixture::new(Read::new);
        fx.write("bad.pdf", "%PDF-1.7\ninvalid");
        assert!(fx.output(json!({"path":"bad.pdf"})).await.is_err());
        let mut bytes = pdf();
        bytes.resize(MAX_BYTES + 1, 0);
        std::fs::write(fx.path("big.pdf"), bytes).unwrap();
        assert!(
            fx.output(json!({"path":"big.pdf"}))
                .await
                .unwrap_err()
                .to_string()
                .contains("3 MiB")
        );
    }
}
