//! Streaming UI helpers — cursor blink.

use std::time::Instant;

#[derive(Debug)]
pub struct StreamingCursor {
    started: Instant,
    pub visible: bool,
}

impl Default for StreamingCursor {
    fn default() -> Self {
        Self {
            started: Instant::now(),
            visible: true,
        }
    }
}

impl StreamingCursor {
    pub fn tick(&mut self) -> bool {
        // ~530ms blink
        let visible = (self.started.elapsed().as_millis() / 530).is_multiple_of(2);
        let changed = self.visible != visible;
        self.visible = visible;
        changed
    }

    pub fn glyph(&self) -> &'static str {
        if self.visible {
            "▌"
        } else {
            " "
        }
    }
}
