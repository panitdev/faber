//! A tool call's result, as Faber keeps it.

use rmcp::model::{CallToolResult, ContentBlock, ResourceContents};

/// One block of a result.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Content {
    Text(String),
    /// An image, still base64 as the server sent it.
    Image {
        mime_type: String,
        data: String,
    },
    /// Anything Faber does not carry yet (audio, a binary resource): what it
    /// was, so the model can be told something was there.
    Other {
        kind: String,
        detail: String,
    },
}

impl Content {
    /// The block as the model reads it while tool results are text only.
    pub fn as_text(&self) -> String {
        match self {
            Content::Text(text) => text.clone(),
            Content::Image { mime_type, data } => {
                format!("[image omitted: {mime_type}, {}]", size(decoded_len(data)))
            }
            Content::Other { kind, detail } => format!("[{kind} omitted: {detail}]"),
        }
    }
}

/// A tool call's answer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Outcome {
    pub content: Vec<Content>,
    /// The tool reported a failure (`isError`). Its content says what.
    pub is_error: bool,
    /// Text was cut to fit the result cap.
    pub truncated: bool,
}

impl Outcome {
    /// All the content as one text, blocks separated by blank lines.
    pub fn text(&self) -> String {
        self.content
            .iter()
            .map(Content::as_text)
            .collect::<Vec<_>>()
            .join("\n\n")
    }
}

/// Maps a server's result, cutting its text to `cap` bytes in all. An
/// image's data does not count: it is not text the model reads.
pub(crate) fn outcome(result: CallToolResult, cap: usize) -> Outcome {
    let mut content: Vec<Content> = result.content.into_iter().map(block).collect();
    // A tool that answers only with structured content still answers.
    if content.is_empty()
        && let Some(structured) = result.structured_content
    {
        content.push(Content::Text(structured.to_string()));
    }
    let mut left = cap;
    let mut truncated = false;
    for block in &mut content {
        let Content::Text(text) = block else { continue };
        if truncated {
            text.clear();
        } else if text.len() > left {
            let mut end = left;
            while !text.is_char_boundary(end) {
                end -= 1;
            }
            text.truncate(end);
            text.push_str(&format!("\n[result truncated at {} bytes]", cap));
            truncated = true;
        } else {
            left -= text.len();
        }
    }
    if truncated {
        content.retain(|block| !matches!(block, Content::Text(text) if text.is_empty()));
    }
    Outcome {
        content,
        is_error: result.is_error.unwrap_or(false),
        truncated,
    }
}

fn block(block: ContentBlock) -> Content {
    match block {
        ContentBlock::Text(text) => Content::Text(text.text),
        ContentBlock::Image(image) => Content::Image {
            mime_type: image.mime_type,
            data: image.data,
        },
        ContentBlock::Audio(audio) => Content::Other {
            kind: "audio".into(),
            detail: format!("{}, {}", audio.mime_type, size(decoded_len(&audio.data))),
        },
        ContentBlock::Resource(embedded) => match embedded.resource {
            ResourceContents::TextResourceContents { text, .. } => Content::Text(text),
            ResourceContents::BlobResourceContents {
                uri,
                mime_type,
                blob,
                ..
            } => Content::Other {
                kind: "resource".into(),
                detail: format!(
                    "{uri}, {}, {}",
                    mime_type.as_deref().unwrap_or("unknown type"),
                    size(decoded_len(&blob))
                ),
            },
            _ => Content::Other {
                kind: "resource".into(),
                detail: "an unknown kind of resource".into(),
            },
        },
        ContentBlock::ResourceLink(link) => Content::Text(format!("[resource: {}]", link.uri)),
        _ => Content::Other {
            kind: "content".into(),
            detail: "an unknown kind of content".into(),
        },
    }
}

fn decoded_len(base64: &str) -> usize {
    let trimmed = base64.trim_end_matches('=');
    trimmed.len() * 3 / 4
}

fn size(bytes: usize) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{} KB", bytes.div_ceil(1024))
    } else {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rmcp::model::ContentBlock;

    fn result(content: Vec<ContentBlock>) -> CallToolResult {
        CallToolResult::success(content)
    }

    #[test]
    fn maps_text_and_images() {
        let mapped = outcome(
            result(vec![
                ContentBlock::text("hello"),
                ContentBlock::image("aGVsbG8gd29ybGQ=", "image/png"),
            ]),
            1024,
        );
        assert_eq!(
            mapped.content,
            vec![
                Content::Text("hello".into()),
                Content::Image {
                    mime_type: "image/png".into(),
                    data: "aGVsbG8gd29ybGQ=".into(),
                },
            ]
        );
        assert!(!mapped.is_error && !mapped.truncated);
        assert_eq!(mapped.text(), "hello\n\n[image omitted: image/png, 11 B]");
    }

    #[test]
    fn caps_text_across_blocks() {
        let mapped = outcome(
            result(vec![
                ContentBlock::text("abcd"),
                ContentBlock::text("éfgh"),
                ContentBlock::text("never"),
            ]),
            6,
        );
        assert!(mapped.truncated);
        assert_eq!(
            mapped.content,
            vec![
                Content::Text("abcd".into()),
                // Two bytes left lands on é's boundary.
                Content::Text("é\n[result truncated at 6 bytes]".into()),
            ]
        );
    }

    #[test]
    fn cuts_on_a_char_boundary() {
        let mapped = outcome(result(vec![ContentBlock::text("aé")]), 2);
        assert_eq!(
            mapped.content,
            vec![Content::Text("a\n[result truncated at 2 bytes]".into())]
        );
    }

    #[test]
    fn keeps_the_error_flag() {
        let mut failed = result(vec![ContentBlock::text("nope")]);
        failed.is_error = Some(true);
        assert!(outcome(failed, 100).is_error);
    }

    #[test]
    fn structured_only_is_text() {
        let mut structured = result(Vec::new());
        structured.structured_content = Some(serde_json::json!({"ok": true}));
        assert_eq!(outcome(structured, 100).text(), r#"{"ok":true}"#);
    }

    #[test]
    fn audio_is_described() {
        let audio = ContentBlock::audio("AAAA", "audio/wav");
        assert_eq!(
            outcome(result(vec![audio]), 100).text(),
            "[audio omitted: audio/wav, 3 B]"
        );
    }
}
