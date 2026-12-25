#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Key {
    Older,
    Newer,
    PageOlder,
    PageNewer,
    First,
    Latest,
    DetailsUp,
    DetailsDown,
    Processes,
    SortField,
    Live,
    ReverseSort,
    Overview,
    Quit,
    Jump,
    Search,
    Unpin,
    ZoomIn,
    ZoomOut,
    Axis,
    Help,
    Focus(u8),
    NextPeak,
    PrevPeak,
    Enter,
    Cancel,
    Backspace,
    Text(char),
}

#[derive(Default)]
pub(super) struct Input {
    escape: bool,
    sequence: Option<u8>,
    utf8: Vec<u8>,
}

impl Input {
    /// Finish a pending bare Escape after the caller's input poll times out.
    pub(super) fn idle(&mut self) -> Option<Key> {
        if self.escape {
            self.escape = false;
            Some(Key::Cancel)
        } else {
            None
        }
    }

    pub(super) fn decode(&mut self, byte: u8, editing: bool) -> Option<Key> {
        if self.escape {
            self.escape = false;
            if matches!(byte, b'[' | b'O') {
                self.sequence = Some(0);
                self.utf8.clear();
                return None;
            }
            // ESC is only unambiguous after an idle poll. Treat a following
            // ordinary byte as input, so a quick key after ESC is not lost.
        }
        if self.sequence.is_some() {
            return self.sequence_byte(byte);
        }
        if byte == 0x1b {
            self.utf8.clear();
            self.escape = true;
            return None;
        }
        if matches!(byte, b'\r' | b'\n') {
            self.utf8.clear();
            return Some(Key::Enter);
        }
        if matches!(byte, 8 | 127) {
            self.utf8.clear();
            return Some(Key::Backspace);
        }
        if matches!(byte, 3 | 4) || (!editing && byte == b'q') {
            self.utf8.clear();
            return Some(Key::Quit);
        }

        if editing {
            return self.text_byte(byte);
        }
        self.utf8.clear();
        match byte {
            b'h' => Some(Key::Older),
            b'l' => Some(Key::Newer),
            b'k' => Some(Key::DetailsUp),
            b'j' => Some(Key::DetailsDown),
            b'p' => Some(Key::Processes),
            b's' => Some(Key::SortField),
            b'r' => Some(Key::ReverseSort),
            b'o' => Some(Key::Overview),
            b'g' => Some(Key::Jump),
            b'/' => Some(Key::Search),
            b'u' => Some(Key::Unpin),
            b'+' | b'=' => Some(Key::ZoomIn),
            b'-' => Some(Key::ZoomOut),
            b'a' => Some(Key::Axis),
            b'?' => Some(Key::Help),
            b'0'..=b'4' => Some(Key::Focus(byte - b'0')),
            b'n' => Some(Key::NextPeak),
            b'N' => Some(Key::PrevPeak),
            b' ' => Some(Key::Live),
            _ => None,
        }
    }

    fn text_byte(&mut self, byte: u8) -> Option<Key> {
        if byte < 0x20 || byte == 0x7f {
            self.utf8.clear();
            return None;
        }
        if self.utf8.is_empty() {
            if byte < 0x80 {
                return Some(Key::Text(byte as char));
            }
            if !(0xc2..=0xf4).contains(&byte) {
                return None;
            }
        } else if !(0x80..=0xbf).contains(&byte) {
            self.utf8.clear();
            return self.text_byte(byte);
        }
        self.utf8.push(byte);
        let expected = match self.utf8[0] {
            0xc2..=0xdf => 2,
            0xe0..=0xef => 3,
            _ => 4,
        };
        if self.utf8.len() < expected {
            return None;
        }
        let text = std::str::from_utf8(&self.utf8)
            .ok()
            .and_then(|text| text.chars().next());
        self.utf8.clear();
        text.map(Key::Text)
    }

    fn sequence_byte(&mut self, byte: u8) -> Option<Key> {
        let parameter = self.sequence.unwrap_or(0);
        match byte {
            b'A' => self.finish_sequence(Some(Key::DetailsUp)),
            b'B' => self.finish_sequence(Some(Key::DetailsDown)),
            b'C' => self.finish_sequence(Some(Key::Newer)),
            b'D' => self.finish_sequence(Some(Key::Older)),
            b'H' => self.finish_sequence(Some(Key::First)),
            b'F' => self.finish_sequence(Some(Key::Latest)),
            b'~' => self.finish_sequence(match parameter {
                1 | 7 => Some(Key::First),
                4 | 8 => Some(Key::Latest),
                5 => Some(Key::PageOlder),
                6 => Some(Key::PageNewer),
                _ => None,
            }),
            b'0'..=b'9' => {
                self.sequence = Some(parameter.saturating_mul(10).saturating_add(byte - b'0'));
                None
            }
            // CSI intermediates and private parameter bytes are ignored until
            // the final byte, which safely consumes bracketed paste markers.
            0x20..=0x3f => {
                self.sequence = Some(u8::MAX);
                None
            }
            0x40..=0x7e => self.finish_sequence(None),
            _ => self.finish_sequence(None),
        }
    }

    fn finish_sequence(&mut self, key: Option<Key>) -> Option<Key> {
        self.sequence = None;
        key
    }
}

#[cfg(test)]
mod tests {
    use super::{Input, Key};

    #[test]
    fn decodes_utf8_split_across_reads() {
        let mut input = Input::default();
        assert_eq!(input.decode(0xe2, true), None);
        assert_eq!(input.decode(0x82, true), None);
        assert_eq!(input.decode(0xac, true), Some(Key::Text('€')));
    }

    #[test]
    fn decodes_prompt_modal_keys() {
        let mut input = Input::default();
        assert_eq!(input.decode(b'/', false), Some(Key::Search));
        assert_eq!(input.decode(b'a', true), Some(Key::Text('a')));
        assert_eq!(input.decode(127, true), Some(Key::Backspace));
        assert_eq!(input.decode(b'\r', true), Some(Key::Enter));
        assert_eq!(input.decode(0x1b, true), None);
        assert_eq!(input.idle(), Some(Key::Cancel));
        assert_eq!(input.decode(3, true), Some(Key::Quit));
    }

    #[test]
    fn space_toggles_live_outside_prompts_and_is_text_inside_prompts() {
        let mut input = Input::default();
        assert_eq!(input.decode(b' ', false), Some(Key::Live));
        assert_eq!(input.decode(b' ', true), Some(Key::Text(' ')));
    }

    #[test]
    fn decodes_panel_navigation_keys_and_keeps_them_as_prompt_text() {
        let mut input = Input::default();
        assert_eq!(input.decode(b'?', false), Some(Key::Help));
        assert_eq!(input.decode(b'0', false), Some(Key::Focus(0)));
        assert_eq!(input.decode(b'4', false), Some(Key::Focus(4)));
        assert_eq!(input.decode(b'n', false), Some(Key::NextPeak));
        assert_eq!(input.decode(b'N', false), Some(Key::PrevPeak));
        assert_eq!(input.decode(b'?', true), Some(Key::Text('?')));
        assert_eq!(input.decode(b'1', true), Some(Key::Text('1')));
    }
}
