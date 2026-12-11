//! Windows 7 向けの 32 ビット host: 録画の再生は無し (`cam-idis` を持たない)。ビルドを通すための形だけ
use crate::hub::Frame;

#[allow(dead_code)]
pub enum RecOut {
    Text { viewer_id: String, text: String },
    Frame { viewer_id: String, frame: Frame },
    Live { viewer_id: String },
    Caps { text: String },
}

pub struct Rec;

impl Rec {
    pub fn new(_rtsp_url: &str, _name: &str) -> Option<Rec> {
        None
    }
    pub fn caps(&self) -> Option<String> {
        None
    }
    pub fn on_text(&mut self, _viewer_id: &str, _text: &str) -> Option<Option<bool>> {
        None
    }
    pub fn refuse(&mut self, _viewer_id: &str) {}
    pub fn retain(&mut self, _alive: impl Fn(&str) -> bool) {}
    pub fn poll(&mut self) -> Vec<RecOut> {
        Vec::new()
    }
    pub fn sending(&self) -> Vec<String> {
        Vec::new()
    }
    pub fn pump(&mut self, _viewer_id: &str, _send: &mut dyn FnMut(bool, &[u8]) -> bool) {}
}
