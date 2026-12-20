//! Game Mode encoder disabled in this lean LDAC build.

/// No encoder in this build
#[derive(Clone)]
pub enum Encoder {}

impl Encoder {
    pub fn encode(&mut self, _left: &[f32], _right: &[f32], _out: &mut [u8]) {
        match *self {}
    }
}

pub fn encoder(_joint: bool) -> Option<Encoder> {
    None
}

pub fn silence(_joint: bool, _octets: usize) -> Option<Vec<u8>> {
    None
}

pub fn set_tuning(_floor_quantiser: bool, _fitted_filters: bool) {}
