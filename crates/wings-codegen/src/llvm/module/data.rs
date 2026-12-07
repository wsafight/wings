pub struct DataDescription {
    bytes: Vec<u8>,
    align: u32,
}

impl DataDescription {
    pub fn new() -> Self {
        Self {
            bytes: Vec::new(),
            align: 1,
        }
    }

    pub fn define(&mut self, bytes: Box<[u8]>) {
        self.bytes = bytes.into_vec();
    }

    pub fn set_align(&mut self, align: u32) {
        self.align = align;
    }

    pub(crate) fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    pub(crate) fn align(&self) -> u32 {
        self.align
    }
}

impl Default for DataDescription {
    fn default() -> Self {
        Self::new()
    }
}
