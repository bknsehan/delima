//! Minimal FFI shim for producer-allocated PipeWire video buffers.
//!
//! `libspa` 0.10 exposes `spa_data` as an opaque wrapper with no setters, while
//! `pipewire` 0.10 hands `add_buffer` a raw `*mut pw_buffer`. This crate is the
//! only place that touches those raw structs; `delima-gtk-unity` stays
//! `#![forbid(unsafe_code)]` and calls the safe wrappers here.
//!
//! # FD ownership
//!
//! `PlaneDesc::fd` is **borrowed**. PipeWire does not close fds of
//! producer-allocated buffers: the caller must keep each fd open for the whole
//! lifetime of the `pw_buffer` (until `remove_buffer` or stream teardown) and
//! close it exactly once there. The caller owns the fd in its buffer-slot
//! struct; `remove_buffer` drops the slot. `SPA_DATA_FLAG_DYNAMIC` is never
//! set, so nothing else is allowed to free the descriptor.

#![deny(unsafe_op_in_unsafe_fn)]

use std::ffi::c_void;
use std::fmt;
use std::mem::size_of;
use std::os::fd::RawFd;
use std::ptr::{self, NonNull};

use libspa::buffer::DataType;
use libspa::utils::Id;
use libspa_sys as spa;
use pipewire_sys as pw;

/// Maximum planes accepted in one `spa_buffer`.
pub const MAX_PLANES: usize = 4;

/// `spa_data.type_` value meaning "no preference"; any type is allowed.
pub const DATA_TYPE_UNSPECIFIED: u32 = u32::MAX;

/// `SPA_DATA_DmaBuf` (`spa_data_type`).
pub const DATA_TYPE_DMABUF: u32 = spa::SPA_DATA_DmaBuf;
/// `SPA_DATA_MemFd` (`spa_data_type`).
pub const DATA_TYPE_MEMFD: u32 = spa::SPA_DATA_MemFd;

/// One plane of a producer-allocated buffer.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PlaneDesc {
    /// Borrowed fd; see the module-level ownership contract.
    pub fd: RawFd,
    /// Offset of the plane inside the fd, written to `spa_chunk::offset`.
    pub offset: u32,
    /// Row stride in bytes; must be positive.
    pub stride: i32,
    /// Valid plane size in bytes; must be non-zero.
    pub size: u32,
    /// Maximum plane size in bytes; must be at least `size`.
    pub maxsize: u32,
}

/// Chunk values written when a frame finishes (or fails).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FrameChunk {
    /// `spa_chunk::offset`.
    pub offset: u32,
    /// `spa_chunk::stride`.
    pub stride: i32,
    /// `spa_chunk::size`.
    pub size: u32,
    /// Sets `SPA_CHUNK_FLAG_CORRUPTED` when true.
    pub corrupted: bool,
}

/// One damage rectangle for `SPA_META_VideoDamage`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DamageRegion {
    /// Left edge in pixels.
    pub x: i32,
    /// Top edge in pixels.
    pub y: i32,
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
}

/// Rejection reasons for malformed buffer descriptions.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum BufferError {
    /// Empty plane list.
    EmptyPlanes,
    /// More planes than [`MAX_PLANES`].
    TooManyPlanes(usize),
    /// A plane field is invalid.
    InvalidPlane {
        /// Index in the plane list.
        index: usize,
        /// What failed.
        reason: &'static str,
    },
    /// The `pw_buffer` has no `spa_buffer` or no data entries.
    NoData,
    /// `spa_buffer::n_datas` is smaller than the plane list.
    PlaneCount {
        /// Requested planes.
        planes: usize,
        /// Available `spa_data` entries.
        available: u32,
    },
    /// A `spa_data` entry has a null `chunk`.
    NullChunk,
    /// `attach_slot_id` received `usize::MAX`, which cannot be encoded.
    SlotIdOverflow,
}

impl fmt::Display for BufferError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyPlanes => write!(f, "buffer has no planes"),
            Self::TooManyPlanes(count) => write!(f, "buffer has {count} planes (max {MAX_PLANES})"),
            Self::InvalidPlane { index, reason } => write!(f, "plane {index}: {reason}"),
            Self::NoData => write!(f, "pw_buffer has no spa data"),
            Self::PlaneCount { planes, available } => {
                write!(
                    f,
                    "buffer needs {planes} planes, only {available} available"
                )
            }
            Self::NullChunk => write!(f, "spa_data has no chunk"),
            Self::SlotIdOverflow => write!(f, "slot id overflows the pointer encoding"),
        }
    }
}

impl std::error::Error for BufferError {}

/// Validates a plane list before any SPA field is written.
pub fn validate_planes(planes: &[PlaneDesc]) -> Result<(), BufferError> {
    if planes.is_empty() {
        return Err(BufferError::EmptyPlanes);
    }
    if planes.len() > MAX_PLANES {
        return Err(BufferError::TooManyPlanes(planes.len()));
    }
    for (index, plane) in planes.iter().enumerate() {
        let reason = if plane.fd < 0 {
            "negative fd"
        } else if plane.size == 0 {
            "zero size"
        } else if plane.stride <= 0 {
            "non-positive stride"
        } else if plane.maxsize < plane.size {
            "maxsize below size"
        } else {
            continue;
        };
        return Err(BufferError::InvalidPlane { index, reason });
    }
    Ok(())
}

/// Bit for one `spa_data_type` in a `dataType` mask.
pub fn data_type_bit(data_type: DataType) -> u32 {
    let raw = data_type.as_raw();
    if raw < 32 { 1u32 << raw } else { 0 }
}

/// Builds a `SPA_PARAM_BUFFERS_dataType` mask from a preference list.
pub fn data_type_mask_for(data_types: &[DataType]) -> u32 {
    data_types
        .iter()
        .fold(0, |mask, data_type| mask | data_type_bit(*data_type))
}

/// Whether `mask` (as offered by PipeWire in `add_buffer`) allows `data_type`.
pub fn mask_allows(mask: u32, data_type: DataType) -> bool {
    mask == DATA_TYPE_UNSPECIFIED || (mask & data_type_bit(data_type)) != 0
}

/// Reads the `datas[0].type_` bitmask offered by PipeWire in `add_buffer`.
pub fn buffer_data_type_mask(raw: *mut pw::pw_buffer) -> u32 {
    PwBuffer::from_raw(raw).map_or(0, PwBuffer::data_type_mask)
}

/// A checked, non-null `pw_buffer` pointer.
#[derive(Clone, Copy)]
pub struct PwBuffer(NonNull<pw::pw_buffer>);

impl fmt::Debug for PwBuffer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("PwBuffer").field(&self.0.as_ptr()).finish()
    }
}

impl PwBuffer {
    /// Wraps a raw pointer supplied by the `add_buffer` callback.
    pub fn from_raw(raw: *mut pw::pw_buffer) -> Option<Self> {
        NonNull::new(raw).map(Self)
    }

    /// Returns the underlying PipeWire buffer pointer for identity checks.
    pub fn raw_ptr(self) -> *mut pw::pw_buffer {
        self.0.as_ptr()
    }

    /// Reads the `datas[0].type_` bitmask offered by PipeWire.
    pub fn data_type_mask(self) -> u32 {
        // SAFETY: `self` is a non-null pw_buffer supplied by PipeWire's
        // `add_buffer` callback; `buffer`/`datas` are validated for null before
        // reading the first spa_data entry.
        unsafe {
            let buffer = (*self.0.as_ptr()).buffer;
            if buffer.is_null() {
                return 0;
            }
            let spa_buffer = &*buffer;
            if spa_buffer.n_datas == 0 || spa_buffer.datas.is_null() {
                return 0;
            }
            (*spa_buffer.datas).type_
        }
    }

    /// Fills a `SPA_DATA_DmaBuf` buffer (one `spa_data` per plane).
    pub fn populate_dmabuf_buffer(self, planes: &[PlaneDesc]) -> Result<(), BufferError> {
        self.populate(planes, DATA_TYPE_DMABUF, spa::SPA_DATA_FLAG_READWRITE)
    }

    /// Fills a `SPA_DATA_MemFd` buffer.
    pub fn populate_memfd_buffer(self, plane: PlaneDesc) -> Result<(), BufferError> {
        self.populate(
            &[plane],
            DATA_TYPE_MEMFD,
            spa::SPA_DATA_FLAG_READWRITE | spa::SPA_DATA_FLAG_MAPPABLE,
        )
    }

    fn populate(self, planes: &[PlaneDesc], data_type: u32, flags: u32) -> Result<(), BufferError> {
        validate_planes(planes)?;
        // SAFETY: `self` is a live pw_buffer owned by PipeWire for the
        // duration of add_buffer; `buffer` is checked non-null, and every
        // `datas[i]` and its `chunk` are validated before any write.
        unsafe {
            let buffer = (*self.0.as_ptr()).buffer;
            if buffer.is_null() {
                return Err(BufferError::NoData);
            }
            let spa_buffer = &*buffer;
            if spa_buffer.datas.is_null() || spa_buffer.n_datas == 0 {
                return Err(BufferError::NoData);
            }
            if spa_buffer.n_datas < planes.len() as u32 {
                return Err(BufferError::PlaneCount {
                    planes: planes.len(),
                    available: spa_buffer.n_datas,
                });
            }
            for index in 0..planes.len() {
                if (*spa_buffer.datas.add(index)).chunk.is_null() {
                    return Err(BufferError::NullChunk);
                }
            }
            for (index, plane) in planes.iter().enumerate() {
                let data = &mut *spa_buffer.datas.add(index);
                data.type_ = data_type;
                data.flags = flags;
                data.fd = i64::from(plane.fd);
                data.mapoffset = 0;
                data.maxsize = plane.maxsize;
                data.data = ptr::null_mut();
                let chunk = &mut *data.chunk;
                chunk.offset = plane.offset;
                chunk.size = plane.size;
                chunk.stride = plane.stride;
                chunk.flags = spa::SPA_CHUNK_FLAG_NONE as i32;
            }
        }
        Ok(())
    }

    /// Updates the first data chunk and, when the consumer negotiated
    /// `SPA_META_VideoDamage`, writes `damage` regions into its metadata.
    pub fn finish_frame_chunk(
        self,
        chunk: FrameChunk,
        damage: &[DamageRegion],
    ) -> Result<(), BufferError> {
        // SAFETY: `self` is a live pw_buffer; the first spa_data and its chunk
        // are checked non-null. Metadata writes stay inside the region bounded
        // by the meta header's byte size.
        unsafe {
            let buffer = (*self.0.as_ptr()).buffer;
            if buffer.is_null() {
                return Err(BufferError::NoData);
            }
            let spa_buffer = &*buffer;
            if spa_buffer.n_datas == 0 || spa_buffer.datas.is_null() {
                return Err(BufferError::NoData);
            }
            let data = &mut *spa_buffer.datas;
            if data.chunk.is_null() {
                return Err(BufferError::NullChunk);
            }
            let raw_chunk = &mut *data.chunk;
            raw_chunk.offset = chunk.offset;
            raw_chunk.stride = chunk.stride;
            raw_chunk.size = chunk.size;
            raw_chunk.flags = if chunk.corrupted {
                spa::SPA_CHUNK_FLAG_CORRUPTED as i32
            } else {
                spa::SPA_CHUNK_FLAG_NONE as i32
            };

            let meta = spa::spa_buffer_find_meta(buffer, spa::SPA_META_VideoDamage);
            if !meta.is_null() {
                let meta = &*meta;
                let capacity = meta.size as usize / size_of::<spa::spa_meta_region>();
                let first = spa::spa_meta_first(meta) as *mut spa::spa_meta_region;
                if capacity > 0 && !first.is_null() {
                    // The array is terminated by an invalid entry or by the
                    // end of the meta buffer, so up to `capacity` regions fit.
                    let count = damage.len().min(capacity);
                    for (index, region) in damage.iter().take(count).enumerate() {
                        *first.add(index) = spa::spa_meta_region {
                            region: spa::spa_region {
                                position: spa::spa_point {
                                    x: region.x,
                                    y: region.y,
                                },
                                size: spa::spa_rectangle {
                                    width: region.width,
                                    height: region.height,
                                },
                            },
                        };
                    }
                    if count < capacity {
                        // An invalid (zero-sized) entry terminates the array;
                        // an empty list clears any stale damage from an
                        // earlier use of this buffer.
                        *first.add(count) = spa::spa_meta_region {
                            region: spa::spa_region {
                                position: spa::spa_point { x: 0, y: 0 },
                                size: spa::spa_rectangle {
                                    width: 0,
                                    height: 0,
                                },
                            },
                        };
                    }
                }
            }
        }
        Ok(())
    }

    /// Stores `slot` in `pw_buffer.user_data` as an integer pointer.
    pub fn attach_slot_id(self, slot: usize) -> Result<(), BufferError> {
        let encoded = slot.checked_add(1).ok_or(BufferError::SlotIdOverflow)?;
        // SAFETY: `self` is a live pw_buffer; `user_data` is reserved for the
        // producer between add_buffer and remove_buffer.
        unsafe {
            (*self.0.as_ptr()).user_data = encoded as *mut c_void;
        }
        Ok(())
    }

    /// Reads the slot id stored by [`PwBuffer::attach_slot_id`].
    pub fn read_slot_id(self) -> Option<usize> {
        // SAFETY: `self` is a live pw_buffer; `user_data` is only ever written
        // by `attach_slot_id` and is never dereferenced.
        let ptr = unsafe { (*self.0.as_ptr()).user_data };
        if ptr.is_null() {
            None
        } else {
            Some(ptr as usize - 1)
        }
    }
}

/// Dequeues the next producer buffer from `stream`.
///
/// `stream` must be the live `pw_stream` passed to the `process` callback.
pub fn dequeue_buffer(stream: *mut pw::pw_stream) -> Option<PwBuffer> {
    if stream.is_null() {
        return None;
    }
    // SAFETY: `stream` is the live pw_stream of the current process callback;
    // PipeWire returns either null or a buffer owned by that stream.
    let raw = unsafe { pw::pw_stream_dequeue_buffer(stream) };
    PwBuffer::from_raw(raw)
}

/// Queues a buffer obtained from [`dequeue_buffer`] back to `stream`.
///
/// The caller must queue a buffer exactly once and only to the stream that
/// dequeued it.
pub fn queue_buffer(stream: *mut pw::pw_stream, buffer: PwBuffer) {
    if stream.is_null() {
        return;
    }
    // SAFETY: `buffer` was dequeued from this same live stream and has not
    // been queued since; PipeWire takes back ownership of the slot.
    unsafe {
        pw::pw_stream_queue_buffer(stream, buffer.0.as_ptr());
    }
}

/// Convenience: an `Id` for a SPA meta type without exposing raw constants.
pub fn meta_type_id(meta_type: u32) -> Id {
    Id(meta_type)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ptr;

    struct Fake {
        _chunks: Box<[spa::spa_chunk]>,
        _datas: Box<[spa::spa_data]>,
        _spa_buffer: Box<spa::spa_buffer>,
        pw: Box<pw::pw_buffer>,
    }

    fn fake(planes: usize) -> Fake {
        let mut chunks = vec![
            spa::spa_chunk {
                offset: 0,
                size: 0,
                stride: 0,
                flags: 0,
            };
            planes
        ]
        .into_boxed_slice();
        let datas = chunks
            .iter_mut()
            .map(|chunk| spa::spa_data {
                type_: DATA_TYPE_UNSPECIFIED,
                flags: 0,
                fd: -1,
                mapoffset: 0,
                maxsize: 0,
                data: ptr::null_mut(),
                chunk: chunk as *mut spa::spa_chunk,
            })
            .collect::<Vec<_>>()
            .into_boxed_slice();
        let mut datas = datas;
        let mut spa_buffer = Box::new(spa::spa_buffer {
            n_metas: 0,
            n_datas: planes as u32,
            metas: ptr::null_mut(),
            datas: datas.as_mut_ptr(),
        });
        let pw = Box::new(pw::pw_buffer {
            buffer: &mut *spa_buffer,
            user_data: ptr::null_mut(),
            size: 0,
            requested: 0,
            time: 0,
        });
        Fake {
            _chunks: chunks,
            _datas: datas,
            _spa_buffer: spa_buffer,
            pw,
        }
    }

    fn plane(fd: RawFd) -> PlaneDesc {
        PlaneDesc {
            fd,
            offset: 0,
            stride: 640,
            size: 640 * 480,
            maxsize: 640 * 480,
        }
    }

    #[test]
    fn slot_id_round_trips_through_user_data() {
        let fake = fake(1);
        let buffer = PwBuffer::from_raw(fake.pw.as_ref() as *const _ as *mut _).unwrap();
        assert_eq!(buffer.read_slot_id(), None);
        buffer.attach_slot_id(0).unwrap();
        assert_eq!(buffer.read_slot_id(), Some(0));
        buffer.attach_slot_id(41).unwrap();
        assert_eq!(buffer.read_slot_id(), Some(41));
        assert_eq!(
            buffer.attach_slot_id(usize::MAX),
            Err(BufferError::SlotIdOverflow)
        );
        assert!(PwBuffer::from_raw(ptr::null_mut()).is_none());
    }

    #[test]
    fn plane_validation_rejects_malformed_descriptors() {
        assert_eq!(validate_planes(&[]), Err(BufferError::EmptyPlanes));
        assert_eq!(
            validate_planes(&[plane(3); MAX_PLANES + 1]),
            Err(BufferError::TooManyPlanes(MAX_PLANES + 1))
        );
        assert_eq!(
            validate_planes(&[PlaneDesc { fd: -1, ..plane(0) }]),
            Err(BufferError::InvalidPlane {
                index: 0,
                reason: "negative fd"
            })
        );
        assert_eq!(
            validate_planes(&[PlaneDesc {
                size: 0,
                ..plane(3)
            }]),
            Err(BufferError::InvalidPlane {
                index: 0,
                reason: "zero size"
            })
        );
        assert_eq!(
            validate_planes(&[PlaneDesc {
                stride: 0,
                ..plane(3)
            }]),
            Err(BufferError::InvalidPlane {
                index: 0,
                reason: "non-positive stride"
            })
        );
        assert_eq!(
            validate_planes(&[PlaneDesc {
                maxsize: 1,
                ..plane(3)
            }]),
            Err(BufferError::InvalidPlane {
                index: 0,
                reason: "maxsize below size"
            })
        );
        assert!(validate_planes(&[plane(3); MAX_PLANES]).is_ok());
    }

    #[test]
    fn data_type_mask_helpers_match_spa_values() {
        assert_eq!(data_type_bit(DataType::DmaBuf), 1 << 3);
        assert_eq!(data_type_bit(DataType::MemFd), 1 << 2);
        let mask = data_type_mask_for(&[DataType::DmaBuf, DataType::MemFd]);
        assert_eq!(mask, (1 << 3) | (1 << 2));
        assert!(mask_allows(mask, DataType::DmaBuf));
        assert!(mask_allows(mask, DataType::MemFd));
        assert!(!mask_allows(1 << 2, DataType::DmaBuf));
        assert!(mask_allows(DATA_TYPE_UNSPECIFIED, DataType::DmaBuf));

        let fake = fake(1);
        let raw = fake.pw.as_ref() as *const _ as *mut _;
        assert_eq!(buffer_data_type_mask(raw), DATA_TYPE_UNSPECIFIED);
        assert!(mask_allows(buffer_data_type_mask(raw), DataType::DmaBuf));
        assert_eq!(buffer_data_type_mask(ptr::null_mut()), 0);
    }

    #[test]
    fn populate_dmabuf_writes_planes_and_finish_frame_chunk() {
        let mut fake = fake(2);
        let raw = fake.pw.as_mut() as *mut _;
        let buffer = PwBuffer::from_raw(raw).unwrap();
        let planes = [
            PlaneDesc {
                fd: 7,
                offset: 64,
                stride: 128,
                size: 1024,
                maxsize: 2048,
            },
            PlaneDesc {
                fd: 8,
                offset: 0,
                stride: 64,
                size: 512,
                maxsize: 512,
            },
        ];
        buffer.populate_dmabuf_buffer(&planes).unwrap();
        // SAFETY: test fixture keeps the spa_buffer/datas/chunks alive.
        unsafe {
            let spa_buffer = &*fake.pw.buffer;
            assert_eq!(spa_buffer.n_datas, 2);
            let first = &*spa_buffer.datas;
            assert_eq!(first.type_, spa::SPA_DATA_DmaBuf);
            assert_eq!(first.flags, spa::SPA_DATA_FLAG_READWRITE);
            assert_eq!(first.fd, 7);
            assert_eq!(first.mapoffset, 0);
            assert_eq!(first.maxsize, 2048);
            assert!(first.data.is_null());
            assert_eq!((*first.chunk).offset, 64);
            assert_eq!((*first.chunk).stride, 128);
            assert_eq!((*first.chunk).size, 1024);
            assert_eq!((*first.chunk).flags, 0);
            let second = &*spa_buffer.datas.add(1);
            assert_eq!(second.fd, 8);
            assert_eq!((*second.chunk).size, 512);
        }
        assert_eq!(
            buffer.populate_dmabuf_buffer(&[]),
            Err(BufferError::EmptyPlanes)
        );
        assert_eq!(
            buffer.populate_dmabuf_buffer(&[plane(1), plane(2), plane(3)]),
            Err(BufferError::PlaneCount {
                planes: 3,
                available: 2
            })
        );

        buffer
            .finish_frame_chunk(
                FrameChunk {
                    offset: 0,
                    stride: 640,
                    size: 4096,
                    corrupted: false,
                },
                &[DamageRegion {
                    x: 0,
                    y: 0,
                    width: 640,
                    height: 480,
                }],
            )
            .unwrap();
        // SAFETY: same fixture; chunk pointer is valid.
        unsafe {
            let chunk = &*(*(*fake.pw.buffer).datas).chunk;
            assert_eq!(chunk.offset, 0);
            assert_eq!(chunk.stride, 640);
            assert_eq!(chunk.size, 4096);
            assert_eq!(chunk.flags, spa::SPA_CHUNK_FLAG_NONE as i32);
        }
        buffer
            .finish_frame_chunk(
                FrameChunk {
                    offset: 0,
                    stride: 0,
                    size: 0,
                    corrupted: true,
                },
                &[],
            )
            .unwrap();
        // SAFETY: same fixture.
        unsafe {
            let chunk = &*(*(*fake.pw.buffer).datas).chunk;
            assert_eq!(chunk.flags, spa::SPA_CHUNK_FLAG_CORRUPTED as i32);
        }
    }

    #[test]
    fn publish_padded_dmabuf_slot_keeps_allocated_stride_offset_size_and_maxsize() {
        let mut fake = fake(1);
        let raw = fake.pw.as_mut() as *mut _;
        let buffer = PwBuffer::from_raw(raw).unwrap();
        let plane = PlaneDesc {
            fd: 11,
            offset: 4096,
            stride: 5632,
            size: 5632 * 768,
            maxsize: 4096 + 5632 * 768,
        };
        buffer.populate_dmabuf_buffer(&[plane]).unwrap();
        buffer
            .finish_frame_chunk(
                FrameChunk {
                    offset: plane.offset,
                    stride: plane.stride,
                    size: plane.size,
                    corrupted: false,
                },
                &[],
            )
            .unwrap();
        // SAFETY: fixture owns the spa_buffer/datas/chunks for the test.
        unsafe {
            let data = &*(*fake.pw.buffer).datas;
            let chunk = &*data.chunk;
            assert_eq!(data.maxsize, plane.maxsize);
            assert_eq!(chunk.offset, 4096);
            assert_eq!(chunk.stride, 5632);
            assert_eq!(chunk.size, 5632 * 768);
            assert_eq!(chunk.flags, spa::SPA_CHUNK_FLAG_NONE as i32);
        }
    }

    #[test]
    fn populate_memfd_marks_the_buffer_mappable() {
        let mut fake = fake(1);
        let raw = fake.pw.as_mut() as *mut _;
        let buffer = PwBuffer::from_raw(raw).unwrap();
        buffer.populate_memfd_buffer(plane(9)).unwrap();
        // SAFETY: test fixture keeps the spa_buffer/datas alive.
        unsafe {
            let data = &*(*fake.pw.buffer).datas;
            assert_eq!(data.type_, spa::SPA_DATA_MemFd);
            assert_eq!(
                data.flags,
                spa::SPA_DATA_FLAG_READWRITE | spa::SPA_DATA_FLAG_MAPPABLE
            );
            assert_eq!(data.fd, 9);
            assert!(data.data.is_null());
            assert_eq!((*data.chunk).size, 640 * 480);
        }
    }

    #[test]
    fn null_buffer_is_rejected_without_dereference() {
        assert!(PwBuffer::from_raw(ptr::null_mut()).is_none());
        assert!(dequeue_buffer(ptr::null_mut()).is_none());
        assert_eq!(meta_type_id(spa::SPA_META_VideoDamage).0, 3);
    }
}
