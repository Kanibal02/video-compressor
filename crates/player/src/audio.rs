//! The sound device: 48 kHz 16-bit stereo through the Windows waveOut functions, polled from
//! the playback thread. Elsewhere there is no sound and the playback clock runs by itself.

/// Sample frames a second.
pub(crate) const RATE: u32 = 48_000;
/// One buffer: 20 ms of sound.
pub(crate) const CHUNK_BYTES: usize = RATE as usize / 50 * 4;

/// Volume of a new player. Half, because clips can be far louder than whatever was playing
/// before and the first press of play shouldn't startle anyone.
pub(crate) const DEFAULT_VOLUME: f32 = 0.5;

/// Test runs never touch the sound device: `VIDCOMP_NO_SOUND` says so directly, and
/// `VIDCOMP_GUI_POS` (test placement of the window) marks a run nobody asked to hear.
#[cfg_attr(not(windows), allow(dead_code))]
fn silenced() -> bool {
    ["VIDCOMP_NO_SOUND", "VIDCOMP_GUI_POS"]
        .iter()
        .any(|v| std::env::var_os(v).is_some())
}

#[cfg(windows)]
pub(crate) use windows::Output;

#[cfg(windows)]
mod windows {
    use windows_sys::Win32::Media::Audio::{
        HWAVEOUT, WAVE_FORMAT_PCM, WAVE_MAPPER, WAVEFORMATEX, WAVEHDR, WHDR_DONE, WHDR_PREPARED,
        waveOutClose, waveOutGetPosition, waveOutOpen, waveOutPause, waveOutPrepareHeader,
        waveOutReset, waveOutRestart, waveOutUnprepareHeader, waveOutWrite,
    };
    use windows_sys::Win32::Media::{MMTIME, TIME_BYTES, TIME_SAMPLES};

    use super::{CHUNK_BYTES, RATE};

    /// Buffers in the device's queue: 160 ms.
    const BUFFERS: usize = 8;
    const HEADER: u32 = std::mem::size_of::<WAVEHDR>() as u32;

    /// The header and the samples the device reads. Both are boxed so they stay put while
    /// the device holds their addresses.
    struct Buffer {
        header: Box<WAVEHDR>,
        data: Box<[u8; CHUNK_BYTES]>,
    }

    pub(crate) struct Output {
        device: HWAVEOUT,
        buffers: Vec<Buffer>,
    }

    impl Output {
        /// Opens the default device, paused. `None` when there is none or this is a test run.
        pub fn open() -> Option<Self> {
            if super::silenced() {
                return None;
            }
            let format = WAVEFORMATEX {
                wFormatTag: WAVE_FORMAT_PCM as u16,
                nChannels: 2,
                nSamplesPerSec: RATE,
                nAvgBytesPerSec: RATE * 4,
                nBlockAlign: 4,
                wBitsPerSample: 16,
                cbSize: 0,
            };
            let mut device: HWAVEOUT = std::ptr::null_mut();
            // SAFETY: `device` and `format` live across the call; no callback is asked for.
            let opened = unsafe { waveOutOpen(&mut device, WAVE_MAPPER, &format, 0, 0, 0) };
            if opened != 0 {
                return None;
            }
            // SAFETY: the device was just opened.
            unsafe { waveOutPause(device) };
            let buffers = (0..BUFFERS)
                .map(|_| Buffer {
                    // SAFETY: WAVEHDR is a plain C struct for which all-zero is valid.
                    header: Box::new(unsafe { std::mem::zeroed() }),
                    data: Box::new([0; CHUNK_BYTES]),
                })
                .collect();
            Some(Self { device, buffers })
        }

        pub fn start(&mut self) {
            // SAFETY: the device is open.
            unsafe { waveOutRestart(self.device) };
        }

        fn free(header: &WAVEHDR) -> bool {
            // The device sets the flag from its own thread.
            // SAFETY: a read of a field of a live header (the struct is packed).
            let flags = unsafe { std::ptr::addr_of!(header.dwFlags).read_unaligned() };
            flags & WHDR_PREPARED == 0 || flags & WHDR_DONE != 0
        }

        /// Whether the device still has sound queued.
        pub fn busy(&self) -> bool {
            self.buffers.iter().any(|b| !Self::free(&b.header))
        }

        pub fn has_room(&self) -> bool {
            self.buffers.iter().any(|b| Self::free(&b.header))
        }

        /// Queues up to one buffer of samples; only call when there is room.
        pub fn write(&mut self, pcm: &[u8]) {
            let device = self.device;
            let Some(buffer) = self.buffers.iter_mut().find(|b| Self::free(&b.header)) else {
                return;
            };
            let header: *mut WAVEHDR = &mut *buffer.header;
            let len = pcm.len().min(CHUNK_BYTES);
            // SAFETY: the device is done with this buffer (or never had it), so it may be
            // unprepared and refilled. Header and data are heap allocations that live until
            // `drop` has reset the device.
            unsafe {
                if (*header).dwFlags & WHDR_PREPARED != 0 {
                    waveOutUnprepareHeader(device, header, HEADER);
                }
                buffer.data[..len].copy_from_slice(&pcm[..len]);
                *header = std::mem::zeroed();
                (*header).lpData = buffer.data.as_mut_ptr();
                (*header).dwBufferLength = len as u32;
                if waveOutPrepareHeader(device, header, HEADER) == 0 {
                    waveOutWrite(device, header, HEADER);
                }
            }
        }

        /// Sample frames played since the device was opened.
        pub fn played(&self) -> u64 {
            // SAFETY: MMTIME is a plain C struct for which all-zero is valid.
            let mut time: MMTIME = unsafe { std::mem::zeroed() };
            time.wType = TIME_SAMPLES;
            // SAFETY: the device is open and `time` is a live MMTIME of the size passed.
            let ok = unsafe {
                waveOutGetPosition(self.device, &mut time, std::mem::size_of::<MMTIME>() as u32)
            };
            if ok != 0 {
                return 0;
            }
            // SAFETY: the driver says in `wType` which member it filled; both are u32.
            unsafe {
                match time.wType {
                    TIME_SAMPLES => u64::from(time.u.sample),
                    TIME_BYTES => u64::from(time.u.cb) / 4,
                    _ => 0,
                }
            }
        }
    }

    impl Drop for Output {
        fn drop(&mut self) {
            // SAFETY: reset returns every buffer before it is unprepared and freed.
            unsafe {
                waveOutReset(self.device);
                for buffer in &mut self.buffers {
                    let header: *mut WAVEHDR = &mut *buffer.header;
                    if (*header).dwFlags & WHDR_PREPARED != 0 {
                        waveOutUnprepareHeader(self.device, header, HEADER);
                    }
                }
                waveOutClose(self.device);
            }
        }
    }
}

#[cfg(not(windows))]
pub(crate) struct Output;

#[cfg(not(windows))]
impl Output {
    pub fn open() -> Option<Self> {
        None
    }
    pub fn start(&mut self) {}
    pub fn busy(&self) -> bool {
        false
    }
    pub fn has_room(&self) -> bool {
        false
    }
    pub fn write(&mut self, _pcm: &[u8]) {}
    pub fn played(&self) -> u64 {
        0
    }
}
