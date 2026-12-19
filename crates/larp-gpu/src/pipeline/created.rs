//! Every pipeline the title creates, kept on disk as the title described
//! it with the containers of its shaders, so that the next start can make
//! the host pipeline of each before the title creates it (`make::listed`).
//!
//! The title creates its whole set while it loads, the same in every run:
//! some 60,000 in its first seconds, before its menu (54,474 vertex and
//! pixel pipelines, its 2,682 compute, 2,829 with a mesh stage), and some
//! 23,500 after the start is pressed, about 23 s before its world's first
//! frame (21,984 of them with a mesh stage: the world's materials); tens
//! more in minutes of play. It never says which of
//! them a place in the world draws with: its own are precompiled, so it
//! creates every permutation and binds what it needs. Compiled anew the
//! second batch takes minutes (3.5 of them on 32 threads) and
//! the title gives it 23 seconds; with this list they are compiled while
//! the menu shows.
//!
//! A record is one creation: its shaders by stage and container hash, then
//! the subobjects of its stream that the graphics state reads
//! (`GraphicsState::read`), as the title passed them, with an input
//! layout's elements and names written out in place of its pointers. A
//! record replayed goes through the same reading as the title's call, so
//! the list outlives a change to how those subobjects are read, and a
//! change to the translator. A subobject type the reading newly takes is
//! not in the records written before: the runs after such a change list
//! those creations again, and the files are then to be deleted for a run
//! to write anew.
//!
//! Three files beside the pipelines' blobs. [`FILE`]: [`TAG`], then each record
//! behind its length. [`SHADERS_FILE`]: the containers the records name.
//! [`QUADS_FILE`]: the keys of the pipelines a draw asked a quad mask
//! variant of, which the title says only at the draw ([`note_quad`]). A
//! run appends what the files lack; creations are told apart by the key a
//! title pipeline has across runs (`make::key_of`: the title's bytes can
//! differ in their padding). The creating thread only puts its record
//! aside ([`note`]); the files are read and written by whoever saves
//! ([`save`]: the blobs' writer, and the end). A run's first save scans the files
//! and works out every record's key, on the saving thread. A file's
//! reading ends at the first record that does not read (one a kill cut
//! short), and the next append writes over it.

use std::collections::{HashMap, HashSet};
use std::ffi::{CStr, CString};
use std::fs::{File, OpenOptions};
use std::io::{self, BufRead, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::{Arc, Mutex};

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT;
use windows::core::PCSTR;

use super::Shader;
use super::host::GraphicsState;

const FILE: &str = "created-pipelines.bin";
const TAG: &[u8; 8] = b"VICPSOS1";
/// The containers of the listed creations' shaders, each behind its length.
const SHADERS_FILE: &str = "created-shaders.bin";
const SHADERS_TAG: &[u8; 8] = b"VICPSHD1";
const CATALOG_BUFFER_CAPACITY: usize = 64 * 1024;
/// The keys of the pipelines a draw asked a quad mask variant of, a line each.
const QUADS_FILE: &str = "quad-pipelines.txt";
/// The keys of graphics pipelines previously used by draws.
const DRAWN_FILE: &str = "drawn-pipelines.txt";
/// The keys of compute pipelines previously used by dispatches.
const DISPATCHED_FILE: &str = "dispatched-pipelines.txt";
/// Bound for retained graphics pipeline driver code in a run.
const DRAWN_CAP: usize = 6000;
/// Number of sessions a graphics pipeline remains in the retained list.
const DRAWN_AGE: u32 = 10;

/// The stages a record names, by their number in it.
const STAGES: [&str; 8] = ["vertex", "pixel", "domain", "hull", "geometry", "compute", "amplification", "mesh"];

/// The input layout's subobject type: the one whose data is pointers.
const INPUT_LAYOUT: u32 = 12;

/// One creation, taken down while the title's description is read.
pub(crate) struct Record {
    /// Per shader: its stage's number, then its container hash.
    shaders: Vec<u8>,
    count: u8,
    /// The subobjects of a stream, each as its type, its length and its
    /// data; `None` for a description that is no stream.
    state: Option<Vec<u8>>,
}

impl Record {
    pub(crate) fn new(stream: bool) -> Record {
        Record { shaders: Vec::new(), count: 0, state: stream.then(Vec::new) }
    }

    pub(crate) fn shader(&mut self, s: &Shader) {
        let (Some(stage), Ok(hash)) = (STAGES.iter().position(|&n| n == s.stage), u64::from_str_radix(&s.hash, 16))
        else {
            return;
        };
        self.shaders.push(stage as u8);
        self.shaders.extend_from_slice(&hash.to_le_bytes());
        self.count += 1;
    }

    /// Takes down a subobject the graphics state read.
    ///
    /// # Safety
    /// `at` points at a whole subobject of type `kind`, `size` bytes long.
    pub(crate) unsafe fn subobject(&mut self, kind: u32, at: *const u8, size: usize) {
        let Some(state) = &mut self.state else { return };
        let mut data = Vec::new();
        if kind == INPUT_LAYOUT {
            // SAFETY: an input layout's description lies at +8; its
            // elements and their names are the title's, alive for the call.
            unsafe {
                let layout = at.add(8).cast::<D3D12_INPUT_LAYOUT_DESC>().read_unaligned();
                if layout.pInputElementDescs.is_null() {
                    return;
                }
                let elements = std::slice::from_raw_parts(layout.pInputElementDescs, layout.NumElements as usize);
                data.extend_from_slice(&layout.NumElements.to_le_bytes());
                for e in elements {
                    let name = CStr::from_ptr(e.SemanticName.0.cast()).to_bytes();
                    data.extend_from_slice(&(name.len() as u32).to_le_bytes());
                    data.extend_from_slice(name);
                    for field in [
                        e.SemanticIndex,
                        e.Format.0 as u32,
                        e.InputSlot,
                        e.AlignedByteOffset,
                        e.InputSlotClass.0 as u32,
                        e.InstanceDataStepRate,
                    ] {
                        data.extend_from_slice(&field.to_le_bytes());
                    }
                }
            }
        } else {
            // SAFETY: the caller's subobject; its data begins at +4.
            data.extend_from_slice(unsafe { std::slice::from_raw_parts(at.add(4), size.saturating_sub(4)) });
        }
        state.extend_from_slice(&kind.to_le_bytes());
        state.extend_from_slice(&(data.len() as u32).to_le_bytes());
        state.extend_from_slice(&data);
    }

    fn body(&self) -> Vec<u8> {
        let mut body = vec![self.count];
        body.extend_from_slice(&self.shaders);
        body.push(u8::from(self.state.is_some()));
        body.extend_from_slice(self.state.as_deref().unwrap_or_default());
        body
    }
}

/// This run's creations: their keys and their shaders' hashes, and what
/// of them is not looked up in the files yet (records by key, containers
/// by hash); and the pipelines a draw asked a quad mask variant of.
#[derive(Default)]
struct Noted {
    keys: HashSet<String>,
    fresh: Vec<(String, Vec<u8>)>,
    shaders: HashSet<String>,
    fresh_shaders: Vec<Arc<Shader>>,
    quads: HashSet<String>,
    fresh_quads: Vec<String>,
    drawn: HashSet<String>,
    fresh_drawn: Vec<String>,
    dispatched: HashSet<String>,
    fresh_dispatched: Vec<String>,
}

impl Noted {
    fn note(&mut self, key: &str, record: &Record, shaders: &[Arc<Shader>]) {
        if self.keys.insert(key.to_owned()) {
            self.fresh.push((key.to_owned(), record.body()));
            for shader in shaders {
                if self.shaders.insert(shader.hash.clone()) {
                    self.fresh_shaders.push(Arc::clone(shader));
                }
            }
        }
    }
}

static NOTED: Mutex<Option<Noted>> = Mutex::new(None);

/// The title created the pipeline with `key`, described by `record`, of
/// `shaders`: put aside for the next save, with the containers of its
/// shaders, if this run has not seen the key. Nothing is kept without a
/// cache folder.
pub(crate) fn note(key: &str, record: &Record, shaders: &[Arc<Shader>]) {
    if super::blobs::dir().is_none() {
        return;
    }
    let mut noted = NOTED.lock().unwrap_or_else(|e| e.into_inner());
    noted.get_or_insert_with(Noted::default).note(key, record, shaders);
}

/// A draw asked for the quad mask variant of the pipeline with `key`.
pub(crate) fn note_quad(key: &str) {
    if super::blobs::dir().is_none() {
        return;
    }
    let mut noted = NOTED.lock().unwrap_or_else(|e| e.into_inner());
    let noted = noted.get_or_insert_with(Noted::default);
    if noted.quads.insert(key.to_owned()) {
        noted.fresh_quads.push(key.to_owned());
    }
}

/// A graphics pipeline was returned to a draw this run. The list is
/// written once per pipeline, and capped/aged when next read.
pub(crate) fn note_drawn(key: &str) {
    if super::blobs::dir().is_none() {
        return;
    }
    let mut noted = NOTED.lock().unwrap_or_else(|e| e.into_inner());
    let noted = noted.get_or_insert_with(Noted::default);
    if noted.drawn.insert(key.to_owned()) {
        noted.fresh_drawn.push(key.to_owned());
    }
}

/// A dispatch asked for the compute pipeline with `key` (its first ask in
/// this run, `make::ready`).
pub(crate) fn note_dispatched(key: &str) {
    if super::blobs::dir().is_none() {
        return;
    }
    let mut noted = NOTED.lock().unwrap_or_else(|e| e.into_inner());
    let noted = noted.get_or_insert_with(Noted::default);
    if noted.dispatched.insert(key.to_owned()) {
        noted.fresh_dispatched.push(key.to_owned());
    }
}

/// Whether anything waits for a save.
pub(crate) fn waiting() -> bool {
    NOTED
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .is_some_and(|n| !n.fresh.is_empty() || !n.fresh_shaders.is_empty() || !n.fresh_quads.is_empty() || !n.fresh_drawn.is_empty() || !n.fresh_dispatched.is_empty())
}

/// The files as the saves of this run know them: the keys of the list's
/// records, the hashes of the stored containers, each file's length up to
/// its last whole record, and the pipelines with a quad mask variant.
struct Disk {
    keys: HashSet<String>,
    whole: u64,
    shaders: HashSet<String>,
    shaders_whole: u64,
    quads: HashSet<String>,
}

static DISK: Mutex<Option<Disk>> = Mutex::new(None);

impl Disk {
    fn read(dir: &Path) -> io::Result<Self> {
        // Index one pipeline record at a time. The old path read the entire
        // catalogue and retained every Listed record while building the key set.
        let (keys, whole) = index_created_file(&dir.join(FILE))?;
        let (shaders, shaders_whole) = shader_index(&dir.join(SHADERS_FILE))?;
        Ok(Self {
            keys,
            whole,
            shaders,
            shaders_whole,
            quads: read_quads(dir),
        })
    }
}

fn index_created_file(path: &Path) -> io::Result<(HashSet<String>, u64)> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok((HashSet::new(), 0));
        }
        Err(error) => return Err(error),
    };
    index_created_records(BufReader::with_capacity(CATALOG_BUFFER_CAPACITY, file))
}

/// Follow the catalogue reader's stopping rules with a single reusable
/// record buffer. A torn or invalid final record is never indexed and the
/// next save truncates back to the last complete-record boundary.
fn index_created_records(mut input: impl Read) -> io::Result<(HashSet<String>, u64)> {
    let mut keys = HashSet::new();
    let mut tag = [0u8; 8];
    match input.read_exact(&mut tag) {
        Ok(()) if &tag == TAG => {}
        Ok(()) => return Ok((keys, 0)),
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => {
            return Ok((keys, 0));
        }
        Err(error) => return Err(error),
    }
    let mut whole = TAG.len() as u64;
    let mut body = Vec::new();
    loop {
        let mut len = [0u8; 4];
        match input.read_exact(&mut len) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => break,
            Err(error) => return Err(error),
        }
        let len = u64::from(u32::from_le_bytes(len));
        body.clear();
        let read = input.by_ref().take(len).read_to_end(&mut body)? as u64;
        if read != len {
            break;
        }
        let Some(record) = listed(&body) else {
            break;
        };
        keys.insert(record.key());
        whole += 4 + len;
    }
    Ok((keys, whole))
}

fn open_at(path: &Path, whole: u64) -> io::Result<File> {
    let mut file = OpenOptions::new().create(true).truncate(false).write(true).open(path)?;
    file.set_len(whole)?;
    file.seek(SeekFrom::Start(whole))?;
    Ok(file)
}

fn buffered_writer<W: Write>(file: W) -> BufWriter<W> {
    BufWriter::with_capacity(CATALOG_BUFFER_CAPACITY, file)
}

/// Writes `bodies`, each behind its length, at `whole` of the file at
/// `path` (behind `tag` in a new file); the file's length then.
fn append<'a>(path: &Path, whole: u64, tag: &[u8; 8], bodies: impl Iterator<Item = &'a [u8]>) -> io::Result<u64> {
    let mut out = buffered_writer(open_at(path, whole)?);
    let end = write_records(&mut out, whole, tag, bodies).and_then(|end| {
        out.flush()?;
        Ok(end)
    });
    // Discard any unwritten buffer after an error. The next append starts
    // at the last synced boundary and rewrites the batch from there.
    let (file, _) = out.into_parts();
    let end = end?;
    file.sync_data()?;
    Ok(end)
}

fn write_records<'a>(
    out: &mut impl Write,
    mut whole: u64,
    tag: &[u8; 8],
    bodies: impl Iterator<Item = &'a [u8]>,
) -> io::Result<u64> {
    if whole == 0 {
        out.write_all(tag)?;
        whole = tag.len() as u64;
    }
    for body in bodies {
        let len = u32::try_from(body.len())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "pipeline catalog record exceeds u32 length"))?;
        out.write_all(&len.to_le_bytes())?;
        out.write_all(body)?;
        whole += 4 + u64::from(len);
    }
    Ok(whole)
}

fn append_shaders(path: &Path, whole: u64, shaders: &[Arc<Shader>]) -> io::Result<u64> {
    // A shader source is retained until this catalog write succeeds. Clones
    // keep the bytes alive while the writer runs, even if another thread
    // finishes a translation at the same time.
    let sources: Vec<_> = shaders
        .iter()
        .map(|shader| {
            shader.source_container().ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("shader {} lost its source before being catalogued", shader.hash),
                )
            })
        })
        .collect::<io::Result<_>>()?;
    append(path, whole, SHADERS_TAG, sources.iter().map(|source| source.as_ref()))
}

/// Appends what was put aside and the files lack: the containers first,
/// so that the list names no shader the store has not. How many creations
/// it wrote and how many the list holds then; `None` with no cache folder
/// or nothing put aside. What a failed write leaves unwritten is put aside
/// again.
pub(crate) fn save() -> Option<io::Result<(usize, usize)>> {
    let dir = super::blobs::dir()?;
    // Held over the writes: one save at a time.
    let result = {
        let mut disk = DISK.lock().unwrap_or_else(|e| e.into_inner());
        save_to(dir, &mut disk, &NOTED, append_shaders)
    };
    match save_drawn(dir) {
        Err(error) => Some(Err(error)),
        Ok(()) => match save_dispatched(dir) {
            Ok(()) => result,
            Err(error) => Some(Err(error)),
        },
    }
}

fn save_to(
    dir: &Path,
    disk: &mut Option<Disk>,
    noted: &Mutex<Option<Noted>>,
    append_shaders: impl FnOnce(&Path, u64, &[Arc<Shader>]) -> io::Result<u64>,
) -> Option<io::Result<(usize, usize)>> {
    let (fresh, fresh_shaders, fresh_quads) = {
        let mut noted = noted.lock().unwrap_or_else(|e| e.into_inner());
        let noted = noted.as_mut()?;
        (
            std::mem::take(&mut noted.fresh),
            std::mem::take(&mut noted.fresh_shaders),
            std::mem::take(&mut noted.fresh_quads),
        )
    };
    if fresh.is_empty() && fresh_shaders.is_empty() && fresh_quads.is_empty() {
        return None;
    }
    let put_back = |new_shaders, new, new_quads: Vec<String>| {
        if let Some(noted) = noted.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
            noted.fresh_shaders.extend::<Vec<_>>(new_shaders);
            noted.fresh.extend::<Vec<_>>(new);
            noted.fresh_quads.extend(new_quads);
        }
    };
    let disk = match disk {
        Some(disk) => disk,
        slot => match Disk::read(dir) {
            Ok(index) => slot.insert(index),
            Err(error) => {
                put_back(fresh_shaders, fresh, fresh_quads);
                return Some(Err(error));
            }
        },
    };
    // A source already in the on-disk catalog can be released. New sources
    // stay attached to their Shader until append_shaders confirms the write.
    for shader in &fresh_shaders {
        if disk.shaders.contains(&shader.hash) {
            shader.mark_catalogued();
        }
    }
    let new_shaders: Vec<_> = fresh_shaders
        .iter()
        .filter(|shader| !disk.shaders.contains(&shader.hash))
        .cloned()
        .collect();
    let new: Vec<_> = fresh.into_iter().filter(|(key, _)| !disk.keys.contains(key)).collect();
    let new_quads: Vec<_> = fresh_quads.into_iter().filter(|key| !disk.quads.contains(key)).collect();
    if !new_shaders.is_empty() {
        match append_shaders(&dir.join(SHADERS_FILE), disk.shaders_whole, &new_shaders) {
            Ok(whole) => {
                disk.shaders_whole = whole;
                disk.shaders.extend(new_shaders.iter().map(|s| s.hash.clone()));
                for shader in &new_shaders {
                    shader.mark_catalogued();
                }
            }
            Err(e) => {
                put_back(new_shaders, new, new_quads);
                return Some(Err(e));
            }
        }
    }
    if !new.is_empty() {
        match append(&dir.join(FILE), disk.whole, TAG, new.iter().map(|(_, body)| body.as_slice())) {
            Ok(whole) => disk.whole = whole,
            Err(e) => {
                put_back(Vec::new(), new, new_quads);
                return Some(Err(e));
            }
        }
    }
    let count = new.len();
    disk.keys.extend(new.into_iter().map(|(key, _)| key));
    if !new_quads.is_empty() {
        let written = OpenOptions::new().create(true).append(true).open(dir.join(QUADS_FILE)).and_then(|mut file| {
            file.write_all(new_quads.iter().map(|key| format!("{key}\n")).collect::<String>().as_bytes())
        });
        match written {
            Ok(()) => disk.quads.extend(new_quads),
            Err(e) => {
                put_back(Vec::new(), Vec::new(), new_quads);
                return Some(Err(e));
            }
        }
    }
    Some(Ok((count, disk.keys.len())))
}

fn read_complete(input: &mut impl Read, bytes: &mut [u8]) -> io::Result<bool> {
    match input.read_exact(bytes) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => Ok(false),
        Err(error) => Err(error),
    }
}

/// Hash the saved containers in place in the read buffer. Only complete
/// records advance the append boundary, even when a length was torn.
fn shader_index(path: &Path) -> io::Result<(HashSet<String>, u64)> {
    let mut shaders = HashSet::new();
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok((shaders, 0)),
        Err(error) => return Err(error),
    };
    let mut reader = BufReader::with_capacity(CATALOG_BUFFER_CAPACITY, file);
    let mut tag = [0; SHADERS_TAG.len()];
    if !read_complete(&mut reader, &mut tag)? || &tag != SHADERS_TAG {
        return Ok((shaders, 0));
    }
    let mut whole = SHADERS_TAG.len() as u64;
    let mut length = [0; 4];
    while read_complete(&mut reader, &mut length)? {
        let len = u32::from_le_bytes(length);
        let mut left = len as usize;
        let mut hash = blake3::Hasher::new();
        while left > 0 {
            let bytes = reader.fill_buf()?;
            let count = left.min(bytes.len());
            if count == 0 {
                return Ok((shaders, whole));
            }
            hash.update(&bytes[..count]);
            reader.consume(count);
            left -= count;
        }
        shaders.insert(hash.finalize().to_hex()[..16].to_owned());
        whole += 4 + u64::from(len);
    }
    Ok((shaders, whole))
}

/// Visit only complete records, hashing each container once from its actual bytes.
fn visit_shaders<'a>(bytes: &'a [u8], mut visit: impl FnMut(blake3::Hash, &'a [u8])) -> u64 {
    if !bytes.starts_with(SHADERS_TAG) {
        return 0;
    }
    let mut at = Reader(&bytes[SHADERS_TAG.len()..]);
    let mut whole = SHADERS_TAG.len();
    while let Some(container) = at.u32().and_then(|len| at.bytes(len as usize)) {
        whole += 4 + container.len();
        visit(blake3::hash(container), container);
    }
    whole as u64
}

/// A shader container from the on-disk catalog. The first replay moves its
/// bytes into the global shader table; subsequent records share the Arc.
pub(crate) enum StoredShader {
    Bytes(blake3::Hash, Vec<u8>),
    Shared(Arc<Shader>),
}

/// The listed thread owns this index. Many recipes name the same shader: a
/// repeat should neither hash its bytes again nor contend with live creations.
pub(crate) struct ListedShaders(HashMap<String, StoredShader>);

impl ListedShaders {
    /// In-memory constructor kept for unit tests and offline benchmarks.
    /// Production replay uses `load` so it never holds a whole extra catalog.
    #[cfg(test)]
    pub(crate) fn new(bytes: &[u8]) -> Self {
        let mut entries = HashMap::new();
        visit_shaders(bytes, |full, container| {
            entries.insert(
                full.to_hex()[..16].to_owned(),
                StoredShader::Bytes(full, container.to_vec()),
            );
        });
        Self(entries)
    }

    /// Read shader records one at a time instead of retaining the entire
    /// catalog Vec while the global shader table makes its own containers.
    /// A torn final length or body is ignored, matching `visit_shaders`.
    pub(crate) fn load() -> Self {
        let Some(dir) = super::blobs::dir() else { return Self(HashMap::new()) };
        let Ok(file) = File::open(dir.join(SHADERS_FILE)) else { return Self(HashMap::new()) };
        let Ok(file_len) = file.metadata().map(|metadata| metadata.len()) else {
            return Self(HashMap::new());
        };
        let reader = BufReader::with_capacity(CATALOG_BUFFER_CAPACITY, file);
        Self(read_owned_shaders(reader, file_len).unwrap_or_default())
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub(crate) fn resolve(&mut self, stage: &'static str, short: &str) -> Option<Arc<Shader>> {
        let stored = self.0.get_mut(short)?;
        match stored {
            StoredShader::Shared(shader) => Some(Arc::clone(shader)),
            StoredShader::Bytes(full, bytes) => {
                let full = *full;
                let owned = std::mem::take(bytes);
                let shader = super::shader_hashed_owned(stage, owned, full);
                *stored = StoredShader::Shared(shader.clone());
                Some(shader)
            }
        }
    }
}

/// File records are kept in insertion order, with the last complete duplicate
/// hash winning just as it did in the old borrowed-slice index.
fn read_owned_shaders(mut reader: impl Read, file_len: u64) -> io::Result<HashMap<String, StoredShader>> {
    let mut entries = HashMap::new();
    if file_len < SHADERS_TAG.len() as u64 {
        return Ok(entries);
    }
    let mut tag = [0u8; 8];
    if reader.read_exact(&mut tag).is_err() || &tag != SHADERS_TAG {
        return Ok(entries);
    }
    let mut remaining = file_len - SHADERS_TAG.len() as u64;
    loop {
        if remaining < 4 {
            break;
        }
        let mut length = [0u8; 4];
        if reader.read_exact(&mut length).is_err() {
            break;
        }
        remaining -= 4;
        let length = u32::from_le_bytes(length) as usize;
        let length_u64 = length as u64;
        if length_u64 > remaining {
            break;
        }
        let mut container = Vec::new();
        container.try_reserve_exact(length).map_err(|error| {
            io::Error::new(io::ErrorKind::OutOfMemory, error)
        })?;
        container.resize(length, 0);
        if reader.read_exact(&mut container).is_err() {
            break;
        }
        remaining -= length_u64;
        let full = blake3::hash(&container);
        entries.insert(
            full.to_hex()[..16].to_owned(),
            StoredShader::Bytes(full, container),
        );
    }
    Ok(entries)
}

/// The list of graphics pipelines asked for in earlier runs, with
/// session age and a hard cap so driver code cannot grow without bound.
static DRAWN_KEPT: std::sync::OnceLock<(Vec<(String, u32)>, u32)> = std::sync::OnceLock::new();
static DRAWN_WRITE: Mutex<bool> = Mutex::new(false);
/// Keys successfully appended in this process, needed if a later append
/// fails and the file must be compacted and rewritten from a clean boundary.
static DRAWN_SESSION: std::sync::LazyLock<Mutex<HashSet<String>>> =
    std::sync::LazyLock::new(|| Mutex::new(HashSet::new()));

/// End of the last complete drawn-pipeline record. Only a short trailing hex
/// key is a torn write; a complete 32-digit key without a newline is valid.
fn drawn_whole(bytes: &[u8]) -> usize {
    let start = bytes.iter().rposition(|&byte| byte == b'\n').map_or(0, |at| at + 1);
    let tail = &bytes[start..];
    let key_end = tail.iter().position(|byte| byte.is_ascii_whitespace()).unwrap_or(tail.len());
    let key = &tail[..key_end];
    let partial = !key.is_empty() && key.len() < 32 && key.iter().all(u8::is_ascii_hexdigit);
    if partial { start } else { bytes.len() }
}

/// Rebuild the age-limited drawn history plus keys already saved in this
/// process and the new batch, preserving each earlier session number.
fn drawn_file_text(
    kept: &[(String, u32)],
    already_written: &HashSet<String>,
    fresh: &[String],
    session: u32,
) -> String {
    let mut seen: HashSet<String> = HashSet::new();
    let mut text = String::new();
    for (key, age) in kept {
        if seen.insert(key.clone()) {
            text.push_str(&format!("{key} {age}\n"));
        }
    }
    let mut prior: Vec<String> = already_written
        .iter()
        .filter(|key| seen.insert((**key).clone()))
        .cloned()
        .collect();
    prior.sort_unstable();
    for key in prior {
        text.push_str(&format!("{key} {session}\n"));
    }
    for key in fresh {
        if seen.insert(key.clone()) {
            text.push_str(&format!("{key} {session}\n"));
        }
    }
    text
}

fn drawn_list(text: &str, cap: usize, age: u32) -> (Vec<(String, u32)>, u32) {
    let lines: Vec<(&str, Option<u32>)> = text
        .lines()
        .filter_map(|line| {
            let mut parts = line.split_whitespace();
            let key = parts.next()?;
            Some((key, parts.next().and_then(|n| n.parse::<u32>().ok())))
        })
        .collect();
    let session = lines.iter().filter_map(|&(_, n)| n).max().unwrap_or(0).saturating_add(1);
    let mut last: HashMap<&str, (u32, usize)> = HashMap::new();
    for (at, &(key, n)) in lines.iter().enumerate() {
        let n = n.unwrap_or(session);
        let entry = last.entry(key).or_insert((n, at));
        *entry = (entry.0.max(n), at);
    }
    let mut kept: Vec<(&str, u32, usize)> = last
        .into_iter()
        .filter(|&(_, (n, _))| session - n.min(session) <= age)
        .map(|(key, (n, at))| (key, n, at))
        .collect();
    kept.sort_unstable_by(|a, b| b.1.cmp(&a.1).then(b.2.cmp(&a.2)));
    kept.truncate(cap);
    (kept.into_iter().map(|(key, n, _)| (key.to_owned(), n)).collect(), session)
}

fn drawn_kept() -> &'static (Vec<(String, u32)>, u32) {
    DRAWN_KEPT.get_or_init(|| {
        let bytes = super::blobs::dir()
            .and_then(|dir| std::fs::read(dir.join(DRAWN_FILE)).ok())
            .unwrap_or_default();
        let whole = drawn_whole(&bytes);
        let text = String::from_utf8_lossy(&bytes[..whole]);
        drawn_list(&text, DRAWN_CAP, DRAWN_AGE)
    })
}

/// The keys of graphics pipelines draws of earlier runs asked for and the
/// current session number. The list is read once per process.
pub(crate) fn drawn() -> (HashSet<String>, u32) {
    let (kept, session) = drawn_kept();
    (kept.iter().map(|(key, _)| key.clone()).collect(), *session)
}

/// Persists the graphics pipelines used by this run. The first write
/// atomically compacts the aged list; later writes append this run's new
/// draws. Failed writes put the keys back for the next save.
fn save_drawn(dir: &Path) -> io::Result<()> {
    let fresh = {
        let mut noted = NOTED.lock().unwrap_or_else(|e| e.into_inner());
        let Some(noted) = noted.as_mut() else { return Ok(()) };
        std::mem::take(&mut noted.fresh_drawn)
    };
    if fresh.is_empty() {
        return Ok(());
    }
    let (kept, session) = drawn_kept();
    let mut written = DRAWN_WRITE.lock().unwrap_or_else(|e| e.into_inner());
    let mut already_written = DRAWN_SESSION.lock().unwrap_or_else(|e| e.into_inner());
    let known: HashSet<&str> = kept
        .iter()
        .map(|(key, _)| key.as_str())
        .chain(already_written.iter().map(String::as_str))
        .collect();
    let new: Vec<String> = fresh.into_iter().filter(|key| !known.contains(key.as_str())).collect();
    if new.is_empty() {
        return Ok(());
    }
    let fresh_lines: String = new.iter().map(|key| format!("{key} {session}\n")).collect();
    let result = if *written {
        OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.join(DRAWN_FILE))
            .and_then(|mut file| file.write_all(fresh_lines.as_bytes()))
    } else {
        let text = drawn_file_text(kept, &already_written, &new, *session);
        let temp = dir.join(format!("{DRAWN_FILE}.new"));
        std::fs::write(&temp, text).and_then(|()| std::fs::rename(&temp, dir.join(DRAWN_FILE)))
    };
    match result {
        Ok(()) => {
            already_written.extend(new.iter().cloned());
            *written = true;
            tracing::info!(
                new = new.len(),
                kept_from_earlier_sessions = kept.len(),
                session,
                "pipelines: previously drawn graphics pipelines recorded for the next run"
            );
            Ok(())
        }
        Err(error) => {
            // An append may have written only a prefix. Force the next attempt
            // to atomically rewrite the age-limited history and all successful
            // writes from this process, rather than appending behind the tail.
            *written = false;
            if let Some(noted) = NOTED.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
                noted.fresh_drawn.extend(new);
            }
            Err(error)
        }
    }
}

/// Persists compute pipelines which dispatches actually used. This list is
/// intentionally never aged: the title creates one stable set, and a
/// dispatched compute pipeline is part of the safe first frame.
fn save_dispatched(dir: &Path) -> io::Result<()> {
    let fresh = {
        let mut noted = NOTED.lock().unwrap_or_else(|e| e.into_inner());
        let Some(noted) = noted.as_mut() else { return Ok(()) };
        std::mem::take(&mut noted.fresh_dispatched)
    };
    if fresh.is_empty() {
        return Ok(());
    }
    let known = dispatched();
    let new: Vec<_> = fresh.into_iter().filter(|key| !known.contains(key)).collect();
    if new.is_empty() {
        return Ok(());
    }
    let text: String = new.iter().map(|key| format!("{key}\\n")).collect();
    match OpenOptions::new().create(true).append(true).open(dir.join(DISPATCHED_FILE))
        .and_then(|mut file| file.write_all(text.as_bytes()))
    {
        Ok(()) => {
            tracing::info!(
                new = new.len(),
                listed_before = known.len(),
                "pipelines: compute pipelines used by dispatches recorded for the next run"
            );
            Ok(())
        }
        Err(error) => {
            if let Some(noted) = NOTED.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
                noted.fresh_dispatched.extend(new);
            }
            Err(error)
        }
    }
}


/// The keys of compute pipelines dispatched in earlier runs.
pub(crate) fn dispatched() -> HashSet<String> {
    let Some(dir) = super::blobs::dir() else { return HashSet::new() };
    let listed = std::fs::read_to_string(dir.join(DISPATCHED_FILE)).unwrap_or_default();
    listed.lines().map(str::trim).filter(|line| !line.is_empty()).map(str::to_owned).collect()
}

/// The keys of the pipelines a draw of some run asked a quad mask variant
/// of.
pub(crate) fn quads() -> HashSet<String> {
    super::blobs::dir().map_or_else(HashSet::new, |dir| read_quads(dir))
}

fn read_quads(dir: &Path) -> HashSet<String> {
    let listed = std::fs::read_to_string(dir.join(QUADS_FILE)).unwrap_or_default();
    listed.lines().filter(|l| !l.is_empty()).map(str::to_owned).collect()
}

/// One creation read back from the file.
pub(crate) struct Listed {
    /// Stage and container hash, as `Shader` has them.
    pub(crate) shaders: Vec<(&'static str, String)>,
    /// A stream's subobjects, type and data; `None` if it was no stream.
    state: Option<Vec<(u32, Vec<u8>)>>,
}

impl Listed {
    /// The graphics state the title's call made of these subobjects.
    pub(crate) fn graphics(&self) -> Option<Box<GraphicsState>> {
        let mut graphics = Box::new(GraphicsState::default());
        for (kind, data) in self.state.as_ref()? {
            if *kind == INPUT_LAYOUT {
                let Some((names, elements)) = input_layout(data) else { continue };
                let layout =
                    D3D12_INPUT_LAYOUT_DESC { pInputElementDescs: elements.as_ptr(), NumElements: elements.len() as u32 };
                let mut subobject = [0u64; 3];
                subobject[0] = u64::from(*kind);
                // SAFETY: the layout fits at +8 of the 24 bytes; the state
                // copies the elements and their names (`names` and
                // `elements` live until after the call).
                unsafe {
                    subobject.as_mut_ptr().cast::<u8>().add(8).cast::<D3D12_INPUT_LAYOUT_DESC>().write_unaligned(layout);
                    graphics.read(*kind, subobject.as_ptr().cast());
                }
                drop(names);
            } else {
                // The type, then the data as the title had it at +4; the
                // room of the largest subobject, so a short record reads
                // zeros.
                let mut subobject = [0u8; 4 + 336];
                subobject[..4].copy_from_slice(&kind.to_le_bytes());
                let len = data.len().min(336);
                subobject[4..4 + len].copy_from_slice(&data[..len]);
                // SAFETY: a whole subobject of any type the state reads.
                unsafe { graphics.read(*kind, subobject.as_ptr()) };
            }
        }
        Some(graphics)
    }

    /// The key the title pipeline has across runs (`make::key_of`).
    pub(crate) fn key(&self) -> String {
        super::make::key_of(self.shaders.iter().map(|(stage, hash)| (*stage, hash.as_str())), self.graphics().as_deref())
    }
}

/// An input layout's names and elements from a record's data.
fn input_layout(data: &[u8]) -> Option<(Vec<CString>, Vec<D3D12_INPUT_ELEMENT_DESC>)> {
    let mut at = Reader(data);
    let count = at.u32()?;
    let mut names = Vec::new();
    let mut fields = Vec::new();
    for _ in 0..count {
        let len = at.u32()? as usize;
        names.push(CString::new(at.bytes(len)?).ok()?);
        fields.push([at.u32()?, at.u32()?, at.u32()?, at.u32()?, at.u32()?, at.u32()?]);
    }
    let elements = names
        .iter()
        .zip(fields)
        .map(|(name, f)| D3D12_INPUT_ELEMENT_DESC {
            SemanticName: PCSTR(name.as_ptr().cast()),
            SemanticIndex: f[0],
            Format: DXGI_FORMAT(f[1] as i32),
            InputSlot: f[2],
            AlignedByteOffset: f[3],
            InputSlotClass: D3D12_INPUT_CLASSIFICATION(f[4] as i32),
            InstanceDataStepRate: f[5],
        })
        .collect();
    Some((names, elements))
}

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn bytes(&mut self, len: usize) -> Option<&'a [u8]> {
        let (taken, rest) = self.0.split_at_checked(len)?;
        self.0 = rest;
        Some(taken)
    }

    fn u8(&mut self) -> Option<u8> {
        self.bytes(1).map(|b| b[0])
    }

    fn u32(&mut self) -> Option<u32> {
        self.bytes(4).and_then(|b| b.try_into().ok()).map(u32::from_le_bytes)
    }

    fn u64(&mut self) -> Option<u64> {
        self.bytes(8).and_then(|b| b.try_into().ok()).map(u64::from_le_bytes)
    }
}

/// One record's body.
fn listed(body: &[u8]) -> Option<Listed> {
    let mut at = Reader(body);
    let mut shaders = Vec::new();
    for _ in 0..at.u8()? {
        let stage = *STAGES.get(usize::from(at.u8()?))?;
        shaders.push((stage, format!("{:016x}", at.u64()?)));
    }
    let state = match at.u8()? {
        0 => None,
        _ => {
            let mut state = Vec::new();
            while !at.0.is_empty() {
                let kind = at.u32()?;
                let len = at.u32()? as usize;
                state.push((kind, at.bytes(len)?.to_vec()));
            }
            Some(state)
        }
    };
    Some(Listed { shaders, state })
}

/// The records of a file's bytes, and the length up to the last whole one
/// (0 for a file of another tag, or none).
fn parse(bytes: &[u8]) -> (Vec<Listed>, u64) {
    let mut records = Vec::new();
    if !bytes.starts_with(TAG) {
        return (records, 0);
    }
    let mut at = Reader(&bytes[TAG.len()..]);
    let mut whole = TAG.len();
    while let Some(record) = at.u32().and_then(|len| Some((len, at.bytes(len as usize)?))).and_then(|(len, body)| {
        listed(body).map(|l| (len, l))
    }) {
        whole += 4 + record.0 as usize;
        records.push(record.1);
    }
    (records, whole as u64)
}

/// Every creation the file holds; empty with no cache
/// folder or no file.
pub(crate) fn list() -> Vec<Listed> {
    let Some(dir) = super::blobs::dir() else { return Vec::new() };
    parse(&std::fs::read(dir.join(FILE)).unwrap_or_default()).0
}

#[cfg(test)]
mod drawn_list_tests {
    use super::{drawn_list, DRAWN_CAP, DRAWN_AGE};

    #[test]
    fn list_tracks_recent_sessions_and_last_draw() {
        let (kept, session) = drawn_list("aaa 1\nbbb 2\naaa 5\nbbb 1\n", DRAWN_CAP, DRAWN_AGE);
        assert_eq!(session, 6);
        assert_eq!(kept, vec![("aaa".to_owned(), 5), ("bbb".to_owned(), 2)]);
    }

    #[test]
    fn list_ages_and_caps_old_pipeline_keys() {
        let (kept, session) = drawn_list("old 2\nedge 3\nnew 12\n", DRAWN_CAP, 10);
        assert_eq!(session, 13);
        assert_eq!(kept.iter().map(|(key, _)| key.as_str()).collect::<Vec<_>>(), ["new", "edge"]);
        let text: String = (0..(DRAWN_CAP + 20)).map(|i| format!("k{i} {}\n", 1 + i as u32 / 1000)).collect();
        let (kept, _) = drawn_list(&text, DRAWN_CAP, DRAWN_AGE);
        assert_eq!(kept.len(), DRAWN_CAP);
    }
}

#[cfg(test)]
#[path = "created/tests.rs"]
mod registration_tests;

#[cfg(test)]
#[path = "created/retry_tests.rs"]
mod retry_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn listed_shaders_share_live_creations_and_ignore_a_torn_last_record() {
        let data = b"synthetic listed shader";
        let mut file = SHADERS_TAG.to_vec();
        file.extend_from_slice(&(data.len() as u32).to_le_bytes());
        file.extend_from_slice(data);
        let whole = file.len();
        file.extend_from_slice(&12u32.to_le_bytes());
        file.push(9);
        let mut count = 0;
        assert_eq!(visit_shaders(&file, |_, _| count += 1), whole as u64);
        assert_eq!(count, 1);
        let live = super::super::shader("pixel", data);
        let mut stored = ListedShaders::new(&file);
        assert!(stored.resolve("pixel", "not in the file").is_none());
        for _ in 0..2 { assert!(Arc::ptr_eq(&live, &stored.resolve("pixel", &live.hash).unwrap())); }
    }

    /// Every listed pixel program with a kill whose killed lanes go on with their quad, in
    /// both forms (`LARP_NO_LIVE_QUADS`): as the translator makes it by default, where the
    /// kill asks the quad's four lanes (`isHelperLane`, `QuadReadLaneAt`) or every lane
    /// goes on, and with the lanes leaving at the kill, where no kill does either and the
    /// program still translates. Names the two programs of issue #353 if the list has them.
    #[test]
    #[ignore = "offline: LARP_LIST_BENCH_DIR is a private, populated pipeline cache"]
    fn listed_pixel_programs_translate_without_live_quads() {
        use larp_shader::emit::{live_quad_kills, live_quads_lowered, translate, translate_leaving_at_kills};
        let Some(dir) = std::env::var_os("LARP_LIST_BENCH_DIR").map(std::path::PathBuf::from) else { return };
        let bytes = std::fs::read(dir.join(SHADERS_FILE)).unwrap();
        let stored = ListedShaders::new(&bytes);
        let [mut programs, mut kills, mut asked, mut went_on, mut changed, mut failed] = [0usize; 6];
        let mut named = Vec::new();
        for (short, stored_shader) in &stored.0 {
            let StoredShader::Bytes(_, container) = stored_shader else { continue };
            let n = live_quad_kills(container);
            if n == 0 {
                continue;
            }
            let Ok(live) = translate(container) else { continue };
            let [quads, all] = live_quads_lowered();
            // (One that fell back by itself is in the other form already.)
            if quads + all == 0 {
                continue;
            }
            programs += 1;
            kills += n;
            asked += quads as usize;
            went_on += all as usize;
            match translate_leaving_at_kills(container) {
                Ok(left) => {
                    assert_eq!(live_quads_lowered(), [0, 0], "{short}: a kill still asks its quad");
                    changed += usize::from(left.dxil != live.dxil);
                    if ["c10e7d95d8266d2a", "43fc2af1f70920f1"].contains(&short.as_str()) {
                        named.push(format!("{short}: {quads} kills ask their quad, {} -> {} bytes", live.dxil.len(), left.dxil.len()));
                    }
                }
                Err(e) => {
                    failed += 1;
                    println!("{short}: does not translate with its killed lanes leaving at the kill: {e}");
                }
            }
        }
        println!(
            "containers={} pixel programs in the live-quads form={programs} (kills {kills}: {asked} ask their quad, \
             {went_on} have every lane go on); with the lanes leaving at the kill: {changed} differ, {failed} do not translate",
            stored.0.len()
        );
        for line in &named {
            println!("{line}");
        }
        assert!(programs > 0, "the list has no pixel program in the live-quads form");
        assert_eq!(failed, 0);
        assert_eq!(changed, programs, "a program is the same in both forms");
    }

    /// How many of the listed programs do not translate for a host whose widest waves are 64
    /// lanes (AMD), and which: a program that does not translate is not drawn or dispatched
    /// with. Run alone (it sets the host's wave size for the process).
    #[test]
    #[ignore = "offline: LARP_LIST_BENCH_DIR is a private, populated pipeline cache"]
    fn listed_programs_translate_for_a_wave64_host() {
        let Some(dir) = std::env::var_os("LARP_LIST_BENCH_DIR").map(std::path::PathBuf::from) else { return };
        let bytes = std::fs::read(dir.join(SHADERS_FILE)).unwrap();
        let stored = ListedShaders::new(&bytes);
        larp_shader::emit::set_host_max_wave(64);
        let mut failed: Vec<(String, String)> = stored
            .0
            .iter()
            .filter_map(|(short, stored_shader)| {
                let StoredShader::Bytes(_, container) = stored_shader else { return None };
                larp_shader::emit::translate(container).err().map(|e| (short.clone(), e.to_string()))
            })
            .collect();
        failed.sort();
        println!("wave64 host: containers={} do not translate={}", stored.0.len(), failed.len());
        for (short, why) in &failed {
            println!("  {short}: {why}");
        }
        let limit: usize = std::env::var("LARP_LIST_BENCH_MAX_FAILED").ok().and_then(|v| v.parse().ok()).unwrap_or(usize::MAX);
        assert!(failed.len() <= limit, "{} programs do not translate for a 64-lane host", failed.len());
    }

    #[test]
    #[ignore = "offline timing: LARP_LIST_BENCH_DIR is a private, populated pipeline cache"]
    fn compare_listed_shader_resolution() {
        use std::time::Instant;
        let Some(dir) = std::env::var_os("LARP_LIST_BENCH_DIR").map(std::path::PathBuf::from) else { return };
        let recipes = parse(&std::fs::read(dir.join(FILE)).unwrap()).0;
        let bytes = std::fs::read(dir.join(SHADERS_FILE)).unwrap();
        let mut expected = None;
        for fast in [false, true, true, false] {
            let began = Instant::now();
            let mut stored = ListedShaders::new(&bytes);
            let mut used = 0;
            let mut fingerprint = blake3::Hasher::new();
            for r in &recipes {
                for (stage, short) in &r.shaders {
                    let s = if fast { stored.resolve(stage, short).unwrap() }
                        else {
                            let StoredShader::Bytes(_, container) = stored.0.get(short).unwrap() else {
                                panic!("offline benchmark starts with an in-memory shader record");
                            };
                            super::super::shader(stage, container)
                        };
                    fingerprint.update(s.stage.as_bytes());
                    fingerprint.update(s.hash.as_bytes());
                    used += 1;
                }
            }
            let digest = fingerprint.finalize();
            assert_eq!(expected.get_or_insert(digest), &digest);
            println!("listed resolver cached={fast} records={} references={used} containers={} ms={:.2}", recipes.len(), stored.0.len(), began.elapsed().as_secs_f64() * 1000.0);
        }
    }
}


#[cfg(test)]
mod drawn_recovery_tests {
    use super::{drawn_file_text, drawn_whole};
    use std::collections::HashSet;

    #[test]
    fn short_trailing_hex_key_is_discarded_but_complete_key_without_newline_is_kept() {
        let key = "a".repeat(32);
        let prefix = format!("{key} 7\n");
        for len in [1, 13, 31] {
            let bytes = format!("{prefix}{}", "b".repeat(len)).into_bytes();
            assert_eq!(drawn_whole(&bytes), prefix.len(), "tail length {len}");
        }
        let full = format!("{prefix}{key}");
        assert_eq!(drawn_whole(full.as_bytes()), full.len());
        let unfamiliar = format!("{prefix}legacy-key");
        assert_eq!(drawn_whole(unfamiliar.as_bytes()), unfamiliar.len());
    }

    #[test]
    fn recovery_rewrites_old_history_and_prior_same_run_appends() {
        let kept = vec![("a".repeat(32), 12), ("b".repeat(32), 10)];
        let prior: HashSet<String> = HashSet::from(["c".repeat(32), "d".repeat(32)]);
        let fresh = vec!["e".repeat(32), "c".repeat(32)];
        let text = drawn_file_text(&kept, &prior, &fresh, 13);
        assert!(text.contains(&format!("{} 12\n", "a".repeat(32))));
        assert!(text.contains(&format!("{} 10\n", "b".repeat(32))));
        assert!(text.contains(&format!("{} 13\n", "c".repeat(32))));
        assert!(text.contains(&format!("{} 13\n", "d".repeat(32))));
        assert!(text.contains(&format!("{} 13\n", "e".repeat(32))));
        assert_eq!(text.lines().count(), 5);
    }
}

#[cfg(test)]
mod streaming_index_tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn streams_complete_pipeline_records_and_ignores_a_torn_tail() {
        let body = [0u8, 0u8]; // no shaders, no graphics state
        let mut bytes = TAG.to_vec();
        bytes.extend_from_slice(&(body.len() as u32).to_le_bytes());
        bytes.extend_from_slice(&body);
        let complete = bytes.len() as u64;
        bytes.extend_from_slice(&4u32.to_le_bytes());
        bytes.push(0); // truncated body

        let (keys, whole) = index_created_records(Cursor::new(bytes)).unwrap();
        assert_eq!(whole, complete);
        assert_eq!(keys.len(), 1);
    }

    #[test]
    fn rejects_wrong_or_short_catalogue_headers_without_indexing() {
        assert_eq!(
            index_created_records(Cursor::new(b"wrongtag")).unwrap(),
            (HashSet::new(), 0)
        );
        assert_eq!(
            index_created_records(Cursor::new(b"short")).unwrap(),
            (HashSet::new(), 0)
        );
    }
}



#[cfg(test)]
mod owned_shader_replay_tests {
    use super::{ListedShaders, StoredShader, SHADERS_TAG, read_owned_shaders};
    use std::io::Cursor;
    use std::sync::Arc;

    fn push(file: &mut Vec<u8>, bytes: &[u8]) {
        file.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
        file.extend_from_slice(bytes);
    }

    #[test]
    fn replay_moves_owned_bytes_once_and_shares_the_shader() {
        let bytes = b"owned replay shader record unique 0x7d31";
        let hash = blake3::hash(bytes);
        let short = hash.to_hex()[..16].to_owned();
        let mut file = SHADERS_TAG.to_vec();
        push(&mut file, bytes);
        push(&mut file, bytes);

        let parsed = read_owned_shaders(Cursor::new(&file), file.len() as u64).unwrap();
        assert_eq!(parsed.len(), 1);
        assert!(matches!(parsed.get(&short), Some(StoredShader::Bytes(_, stored)) if stored.as_slice() == bytes));

        let mut listed = ListedShaders(parsed);
        let first = listed.resolve("pixel", &short).unwrap();
        assert_eq!(first.stage, "pixel");
        assert_eq!(first.hash, short);
        assert!(matches!(listed.0.get(&short), Some(StoredShader::Shared(shader)) if Arc::ptr_eq(shader, &first)));

        let again = listed.resolve("compute", &short).unwrap();
        assert!(Arc::ptr_eq(&first, &again));
        assert_eq!(again.stage, "pixel");
    }

    #[test]
    fn streamed_reader_keeps_complete_records_and_ignores_a_torn_tail() {
        let mut file = SHADERS_TAG.to_vec();
        push(&mut file, b"complete record");
        let complete_end = file.len();
        file.extend_from_slice(&64u32.to_le_bytes());
        file.extend_from_slice(b"partial");

        let parsed = read_owned_shaders(Cursor::new(&file), file.len() as u64).unwrap();
        assert_eq!(parsed.len(), 1);
        let full = blake3::hash(b"complete record");
        let short = full.to_hex()[..16].to_owned();
        assert!(matches!(parsed.get(&short), Some(StoredShader::Bytes(hash, bytes)) if *hash == full && bytes.as_slice() == b"complete record"));
        assert!(complete_end < file.len());
    }

    #[test]
    fn invalid_or_empty_shader_catalogs_load_as_empty() {
        let invalid = b"not a shader catalog";
        assert!(read_owned_shaders(Cursor::new(invalid), invalid.len() as u64).unwrap().is_empty());
        assert!(read_owned_shaders(Cursor::new([0u8; 0]), 0).unwrap().is_empty());

        let mut short_tag = SHADERS_TAG.to_vec();
        short_tag.extend_from_slice(&2u32.to_le_bytes());
        short_tag.push(1);
        assert!(read_owned_shaders(Cursor::new(&short_tag), short_tag.len() as u64).unwrap().is_empty());
    }
}
