//! An AirPlay screen-mirroring sender.
//!
//! The protocol follows doubletake (LGPL-3.0-or-later), see the README.

mod clock;
mod control;
mod crypto;
mod info;
mod pairing;
mod picture;
mod session;
mod sound;
mod srp;
mod tlv;

pub use clock::since_boot;
pub use control::Control;
pub use info::{Info, Size};
pub use pairing::{NotPaired, Pairing, Setup, WrongCode};
pub use picture::Codec;
pub use session::{Connection, Ended, OPENING, SOUND_LAG, SoundOutput, Stream};
pub use sound::{Chunk, RATE, SAMPLES};
