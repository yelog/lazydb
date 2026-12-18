use uuid::Uuid;

use super::editor_language::EditorLanguage;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TextDetailRequest {
    pub title: String,
    pub source_session_id: Uuid,
    pub source_revision: u64,
    pub display_text: String,
    pub copy_text: String,
    pub return_overlay: Option<Box<super::workspace::Overlay>>,
    pub language: EditorLanguage,
}

impl TextDetailRequest {
    pub fn new(
        title: impl Into<String>,
        source_session_id: Uuid,
        source_revision: u64,
        display_text: impl Into<String>,
        copy_text: impl Into<String>,
        return_overlay: Option<Box<super::workspace::Overlay>>,
    ) -> Self {
        Self {
            title: title.into(),
            source_session_id,
            source_revision,
            display_text: display_text.into(),
            copy_text: copy_text.into(),
            return_overlay,
            language: EditorLanguage::Plain,
        }
    }

    pub fn with_language(mut self, language: EditorLanguage) -> Self {
        self.language = language;
        self
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TextDetailState {
    pub title: String,
    pub session_id: Uuid,
    pub source_session_id: Uuid,
    pub source_revision: u64,
    pub revision: u64,
    pub copy_text: String,
    pub return_overlay: Option<Box<super::workspace::Overlay>>,
    pub language: EditorLanguage,
}

#[cfg(test)]
mod tests {
    use super::TextDetailRequest;
    use crate::model::editor_language::EditorLanguage;
    use uuid::Uuid;

    #[test]
    fn request_keeps_display_and_complete_copy_text_separate() {
        let request = TextDetailRequest::new("x", Uuid::nil(), 4, "safe", "full", None);
        assert_eq!(request.display_text, "safe");
        assert_eq!(request.copy_text, "full");
        assert_eq!(request.language, EditorLanguage::Plain);
    }

    #[test]
    fn request_preserves_requested_view_language() {
        let request = TextDetailRequest::new("x", Uuid::nil(), 4, "{}", "{}", None)
            .with_language(EditorLanguage::Json);
        assert_eq!(request.language, EditorLanguage::Json);
    }
}
