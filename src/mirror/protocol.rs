use crate::state::{AppError, AppResult};

pub const SCRCPY_SERVER_VERSION: &str = "5.0.1";
pub const DEVICE_NAME_FIELD_LENGTH: usize = 64;
pub const PACKET_HEADER_SIZE: usize = 12;

pub const CODEC_ID_H264: u32 = 0x6832_3634; // "h264"
pub const CODEC_ID_H265: u32 = 0x6832_3635; // "h265"
pub const CODEC_ID_OPUS: u32 = 0x6f70_7573; // "opus"

pub const SC_PACKET_FLAG_CONFIG: u64 = 1 << 62;
pub const SC_PACKET_FLAG_KEY_FRAME: u64 = 1 << 61;
pub const SC_PACKET_PTS_MASK: u64 = SC_PACKET_FLAG_KEY_FRAME - 1;

pub const POINTER_ID_MOUSE: u64 = u64::MAX; // -1
pub const POINTER_ID_GENERIC_FINGER: u64 = u64::MAX - 1; // -2

pub const CONTROL_MSG_INJECT_TEXT_MAX_LENGTH: usize = 300;
pub const CONTROL_MSG_CLIPBOARD_TEXT_MAX_LENGTH: usize = (1 << 18) - 14;
pub const MAX_MEDIA_PACKET_SIZE: usize = 32 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamSessionMeta {
    pub width: u32,
    pub height: u32,
    pub client_resized: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MediaPacketHeader {
    pub is_config: bool,
    pub is_keyframe: bool,
    pub pts: u64,
    pub payload_len: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PacketHeader {
    Session(StreamSessionMeta),
    Media(MediaPacketHeader),
}

pub fn parse_packet_header(header: &[u8; PACKET_HEADER_SIZE]) -> AppResult<PacketHeader> {
    if (header[0] & 0x80) != 0 {
        let width = u32::from_be_bytes([header[4], header[5], header[6], header[7]]);
        let height = u32::from_be_bytes([header[8], header[9], header[10], header[11]]);
        let client_resized = (header[3] & 1) != 0;
        return Ok(PacketHeader::Session(StreamSessionMeta {
            width,
            height,
            client_resized,
        }));
    }

    let pts_flags = u64::from_be_bytes([
        header[0], header[1], header[2], header[3], header[4], header[5], header[6], header[7],
    ]);
    let payload_len = u32::from_be_bytes([header[8], header[9], header[10], header[11]]);
    if payload_len == 0 || (payload_len as usize) > MAX_MEDIA_PACKET_SIZE {
        return Err(AppError::StreamError(format!(
            "Invalid media packet length: {payload_len}"
        )));
    }

    Ok(PacketHeader::Media(MediaPacketHeader {
        is_config: (pts_flags & SC_PACKET_FLAG_CONFIG) != 0,
        is_keyframe: (pts_flags & SC_PACKET_FLAG_KEY_FRAME) != 0,
        pts: pts_flags & SC_PACKET_PTS_MASK,
        payload_len,
    }))
}

/// Merges H.264 SPS/PPS config packets onto the immediately following media packet,
/// matching scrcpy's `sc_packet_merger`.
#[derive(Debug, Default)]
pub struct ConfigPacketMerger {
    config: Option<Vec<u8>>,
}

impl ConfigPacketMerger {
    pub fn new() -> Self {
        Self { config: None }
    }

    /// Processes an incoming packet. Returns `Some(merged_payload)` when ready to decode,
    /// or `None` if this packet was a config packet cached for the next access unit.
    pub fn push(&mut self, is_config: bool, payload: Vec<u8>) -> Option<Vec<u8>> {
        if is_config {
            self.config = Some(payload);
            return None;
        }

        if let Some(cfg) = self.config.take() {
            let mut merged = Vec::with_capacity(cfg.len() + payload.len());
            merged.extend_from_slice(&cfg);
            merged.extend_from_slice(&payload);
            Some(merged)
        } else {
            Some(payload)
        }
    }

    pub fn replace_config(&mut self, next_cfg: Vec<u8>) -> Option<Vec<u8>> {
        self.config.replace(next_cfg)
    }

    pub fn take_config(&mut self) -> Option<Vec<u8>> {
        self.config.take()
    }
}

pub fn decode_device_name(raw: &[u8; DEVICE_NAME_FIELD_LENGTH]) -> String {
    let end = raw
        .iter()
        .position(|&b| b == 0)
        .unwrap_or(DEVICE_NAME_FIELD_LENGTH);
    String::from_utf8_lossy(&raw[..end]).trim().to_string()
}

/// Android MotionEvent actions (subset used by scrcpy control protocol).
pub mod motion_action {
    pub const DOWN: u8 = 0;
    pub const UP: u8 = 1;
    pub const MOVE: u8 = 2;
    pub const HOVER_MOVE: u8 = 7;
}

/// Android MotionEvent button bitmasks.
pub mod motion_buttons {
    pub const PRIMARY: u32 = 1 << 0;
    pub const SECONDARY: u32 = 1 << 1;
    pub const TERTIARY: u32 = 1 << 2;
}

/// Android KeyEvent actions.
pub mod key_action {
    pub const DOWN: u8 = 0;
    pub const UP: u8 = 1;
}

/// Control messages serialized to scrcpy-server v5.0.1 wire format.
#[derive(Debug, Clone, PartialEq)]
pub enum ControlMessage {
    InjectKeycode {
        action: u8,
        keycode: u32,
        repeat: u32,
        metastate: u32,
    },
    InjectText {
        text: String,
    },
    InjectTouch {
        action: u8,
        pointer_id: u64,
        x: i32,
        y: i32,
        screen_width: u16,
        screen_height: u16,
        pressure: f32,
        action_button: u32,
        buttons: u32,
    },
    InjectScroll {
        x: i32,
        y: i32,
        screen_width: u16,
        screen_height: u16,
        hscroll: f32,
        vscroll: f32,
        buttons: u32,
    },
    BackOrScreenOn {
        action: u8,
    },
    SetClipboard {
        sequence: u64,
        paste: bool,
        text: String,
    },
    SetDisplayPower {
        on: bool,
    },
    RotateDevice,
    ResetVideo,
}

impl ControlMessage {
    pub fn is_droppable_motion(&self) -> bool {
        matches!(
            self,
            Self::InjectTouch {
                action: motion_action::MOVE | motion_action::HOVER_MOVE,
                ..
            }
        )
    }

    pub fn serialize(&self, out: &mut Vec<u8>) {
        out.clear();
        match self {
            Self::InjectKeycode {
                action,
                keycode,
                repeat,
                metastate,
            } => {
                out.push(0);
                out.push(*action);
                out.extend_from_slice(&keycode.to_be_bytes());
                out.extend_from_slice(&repeat.to_be_bytes());
                out.extend_from_slice(&metastate.to_be_bytes());
            }
            Self::InjectText { text } => {
                let truncated = truncate_utf8_bytes(text, CONTROL_MSG_INJECT_TEXT_MAX_LENGTH);
                out.push(1);
                out.extend_from_slice(&(truncated.len() as u32).to_be_bytes());
                out.extend_from_slice(truncated);
            }
            Self::InjectTouch {
                action,
                pointer_id,
                x,
                y,
                screen_width,
                screen_height,
                pressure,
                action_button,
                buttons,
            } => {
                out.push(2);
                out.push(*action);
                out.extend_from_slice(&pointer_id.to_be_bytes());
                out.extend_from_slice(&x.to_be_bytes());
                out.extend_from_slice(&y.to_be_bytes());
                out.extend_from_slice(&screen_width.to_be_bytes());
                out.extend_from_slice(&screen_height.to_be_bytes());
                out.extend_from_slice(&float_to_u16fp(*pressure).to_be_bytes());
                out.extend_from_slice(&action_button.to_be_bytes());
                out.extend_from_slice(&buttons.to_be_bytes());
            }
            Self::InjectScroll {
                x,
                y,
                screen_width,
                screen_height,
                hscroll,
                vscroll,
                buttons,
            } => {
                out.push(3);
                out.extend_from_slice(&x.to_be_bytes());
                out.extend_from_slice(&y.to_be_bytes());
                out.extend_from_slice(&screen_width.to_be_bytes());
                out.extend_from_slice(&screen_height.to_be_bytes());
                let h = float_to_i16fp((*hscroll / 16.0).clamp(-1.0, 1.0));
                let v = float_to_i16fp((*vscroll / 16.0).clamp(-1.0, 1.0));
                out.extend_from_slice(&h.to_be_bytes());
                out.extend_from_slice(&v.to_be_bytes());
                out.extend_from_slice(&buttons.to_be_bytes());
            }
            Self::BackOrScreenOn { action } => {
                out.push(4);
                out.push(*action);
            }
            Self::SetClipboard {
                sequence,
                paste,
                text,
            } => {
                let truncated = truncate_utf8_bytes(text, CONTROL_MSG_CLIPBOARD_TEXT_MAX_LENGTH);
                out.push(9);
                out.extend_from_slice(&sequence.to_be_bytes());
                out.push(u8::from(*paste));
                out.extend_from_slice(&(truncated.len() as u32).to_be_bytes());
                out.extend_from_slice(truncated);
            }
            Self::SetDisplayPower { on } => {
                out.push(10);
                out.push(u8::from(*on));
            }
            Self::RotateDevice => {
                out.push(11);
            }
            Self::ResetVideo => {
                out.push(17);
            }
        }
    }
}

fn float_to_u16fp(x: f32) -> u16 {
    if x <= 0.0 {
        0
    } else if x >= 1.0 {
        0xFFFF
    } else {
        ((x * 65536.0) as u32).min(0xFFFF) as u16
    }
}

fn float_to_i16fp(x: f32) -> i16 {
    let clamped = x.clamp(-1.0, 1.0);
    let scaled = (clamped * 32768.0).round();
    if scaled >= 32767.0 {
        32767
    } else if scaled <= -32768.0 {
        -32768
    } else {
        scaled as i16
    }
}

fn truncate_utf8_bytes(s: &str, max_bytes: usize) -> &[u8] {
    if s.len() <= max_bytes {
        return s.as_bytes();
    }
    let mut end = max_bytes;
    while !s.is_char_boundary(end) && end > 0 {
        end -= 1;
    }
    &s.as_bytes()[..end]
}
