//! A zero basename length ends the manifest. Both peers derive inline mode
//! from its total size. Larger batches get one vector of SEND/REUSE decisions.
//! In either mode the host acknowledges only after the PTY accepts the batch.

use super::*;

pub(super) const INLINE: u64 = 256 * 1024;
const COMMIT: u8 = 0xff;
pub(super) const BUSY: u8 = 4;
pub(super) const STALE_VIEWER: u8 = 5;
pub(super) const STAGING_FAILED: u8 = 6;
pub(super) const DELIVERY_FAILED: u8 = 7;
pub(super) const CHANGED: u8 = 8;

pub(super) fn failure_code(err: &anyhow::Error) -> u8 {
    match err.downcast_ref::<io::Error>().map(io::Error::kind) {
        Some(io::ErrorKind::StorageFull) => NO_SPACE,
        Some(io::ErrorKind::InvalidData) => CHANGED,
        _ => STAGING_FAILED,
    }
}

// Only fixed local messages reach the UI. EOF is ambiguous: in particular
// a pre-v3 daemon still issues tickets but closes an unknown upload stream.
fn status(reply: &mut impl Read) -> Result<u8> {
    let mut byte = [0];
    if let Err(err) = reply.read_exact(&mut byte) {
        if err.kind() == io::ErrorKind::UnexpectedEof {
            bail!("Upload unconfirmed. Check the remote Teal service version.");
        }
        return Err(err.into());
    }
    match byte[0] {
        SEND | REUSE => Ok(byte[0]),
        NO_SPACE => bail!("insufficient space on the host"),
        BUSY => bail!("too many active transfers"),
        STALE_VIEWER => bail!("Viewer disconnected. Reconnect to upload."),
        STAGING_FAILED => bail!("host could not stage files"),
        DELIVERY_FAILED => bail!("terminal did not confirm delivery"),
        CHANGED => bail!("file changed during upload"),
        _ => bail!("invalid upload response"),
    }
}

pub(super) struct Batch {
    header: Vec<u8>,
    data: Vec<u8>,
    pending: Vec<(File, u64)>,
    alive: Weak<()>,
}

// Hash before opening a stream so slow storage never holds a remote worker
// or leaves an unannounced stream in the renewal set.
pub(super) fn prepare(
    ticket: Ticket,
    paths: &[PathBuf],
    event: Option<MoveEvent>,
    alive: Weak<()>,
) -> Result<Batch> {
    ensure!((1..=MAX_FILES).contains(&paths.len()), "invalid file count");
    let active = || ensure_active(&alive);
    let mut sources = Vec::with_capacity(paths.len());
    let mut total = 0u64;
    for path in paths {
        active()?;
        let name = basename(
            path.file_name()
                .and_then(|n| n.to_str())
                .unwrap_or_default(),
        )?;
        let file = source(path)?;
        let len = file.metadata()?.len();
        total = total.checked_add(len).context("upload too large")?;
        sources.push((name, file, len));
    }

    let mut header = ticket.0.to_vec();
    match event {
        Some(position) => write_position(&mut header, position)?,
        None => header.extend(PASTE_POSITION),
    }
    let inline = total <= INLINE;
    let mut data = vec![0; if inline { total as usize } else { CHUNK }];
    let mut offset = 0;
    let mut pending = Vec::new();
    for (name, mut file, len) in sources {
        let mut hash = Sha256::new();
        let mut left = len;
        while left != 0 {
            active()?;
            let n = left.min(CHUNK as u64) as usize;
            let bytes = &mut data[offset..offset + n];
            file.read_exact(bytes)?;
            hash.update(&*bytes);
            if inline {
                offset += n;
            }
            left -= n as u64;
        }
        ensure!(file.metadata()?.len() == len, "file changed during upload");
        header.push(name.len() as u8);
        header.extend_from_slice(name.as_bytes());
        header.extend(len.to_le_bytes());
        header.extend(hash.finalize());
        if !inline {
            pending.push((file, len));
        }
    }
    header.push(0);
    active()?;
    Ok(Batch {
        header,
        data,
        pending,
        alive,
    })
}

impl Batch {
    pub(super) fn send(self, out: &mut impl Write, reply: &mut impl Read) -> Result<()> {
        let Self {
            header,
            mut data,
            pending,
            alive,
        } = self;
        ensure_active(&alive)?;
        out.write_all(&header)?;
        if pending.is_empty() {
            out.write_all(&data)?;
        } else {
            out.flush()?;
            let mut decisions = [0; MAX_FILES];
            decisions[0] = status(reply)?;
            reply.read_exact(&mut decisions[1..pending.len()])?;
            for ((mut file, mut left), decision) in pending.into_iter().zip(decisions) {
                match decision {
                    REUSE => continue,
                    SEND => {}
                    _ => bail!("host rejected the file drop"),
                }
                file.rewind()?;
                while left != 0 {
                    ensure_active(&alive)?;
                    let n = left.min(CHUNK as u64) as usize;
                    file.read_exact(&mut data[..n])?;
                    out.write_all(&data[..n])?;
                    out.flush()?;
                    left -= n as u64;
                }
            }
        }
        ensure_active(&alive)?;
        out.write_all(&[COMMIT])?;
        out.flush()?;
        ensure!(
            status(reply)? == SEND,
            "the host did not confirm the upload"
        );
        Ok(())
    }
}

fn ensure_active(alive: &Weak<()>) -> Result<()> {
    ensure!(alive.strong_count() != 0, "viewer closed");
    Ok(())
}

pub(super) fn receive(
    input: &mut impl Read,
    reply: &mut impl Write,
    store: &Store,
    _viewer: Option<&crate::session::Viewer>,
) -> Result<Staged> {
    let mut input = io::BufReader::new(input);
    let event = read_position(&mut input)?;
    #[cfg(target_os = "linux")]
    let prompt = _viewer.and_then(|viewer| store.shell.as_ref()?.destination(viewer));
    let mut manifest = Vec::new();
    let mut total = 0u64;
    let mut needed = 0u64;
    loop {
        let len = read_code(&mut input)?;
        if len == 0 {
            break;
        }
        ensure!(manifest.len() < MAX_FILES, "too many files in drop");
        let mut name = vec![0; usize::from(len)];
        input.read_exact(&mut name)?;
        let name = basename(std::str::from_utf8(&name)?)?.to_owned();
        let mut size = [0; 8];
        let mut digest = [0; 32];
        input.read_exact(&mut size)?;
        input.read_exact(&mut digest)?;
        let len = u64::from_le_bytes(size);
        total = total.checked_add(len).context("upload too large")?;
        let key = FileKey { name, len, digest };
        let hit = store.lookup(&key);
        #[cfg(target_os = "linux")]
        let hit = hit.filter(|file| match &prompt {
            Some(dest) => file.dir.is_none() && file.path.parent() == Some(&dest.path),
            None => file.dir.is_some(),
        });
        if hit.is_none() {
            needed += len;
        }
        manifest.push((key, hit));
    }
    ensure!(!manifest.is_empty(), "empty file drop");
    let inline = total <= INLINE;
    let dir = if manifest.iter().any(|(_, hit)| hit.is_none()) {
        #[cfg(target_os = "linux")]
        let dir = match &prompt {
            Some(dest) => dest.stage()?,
            None => store.batch_dir()?,
        };
        #[cfg(not(target_os = "linux"))]
        let dir = store.batch_dir()?;
        #[cfg(unix)]
        if needed > available(&File::open(dir.path())?)? {
            return Err(io::Error::from(io::ErrorKind::StorageFull).into());
        }
        Some(Arc::new(dir))
    } else {
        None
    };
    #[cfg(not(unix))]
    let _ = needed;
    if !inline {
        let decisions: Vec<_> = manifest
            .iter()
            .map(|(_, hit)| if hit.is_some() { REUSE } else { SEND })
            .collect();
        reply.write_all(&decisions)?;
        reply.flush()?;
    }

    let mut files = Vec::with_capacity(manifest.len());
    let mut buf = vec![0; total.min(CHUNK as u64) as usize];
    for (key, hit) in manifest {
        if let Some(hit) = hit {
            if inline {
                receive_file_data(
                    &mut input,
                    &mut io::sink(),
                    key.len,
                    Some(key.digest),
                    &mut buf,
                )?;
            }
            files.push(hit);
            continue;
        }
        let batch = dir.as_ref().context("missing staging directory")?;
        let (path, mut file) = create_file(batch, files.len(), &key.name)?;
        receive_file_data(&mut input, &mut file, key.len, Some(key.digest), &mut buf)?;
        drop(file);
        files.push(Arc::new(StagedFile::create(
            batch.clone(),
            path,
            Some(key),
        )?));
    }
    ensure!(read_code(&mut input)? == COMMIT, "incomplete upload");
    #[cfg(target_os = "linux")]
    // Keep the directory descriptor open until the staging directory drops.
    if let Some(dest) = &prompt {
        dest.publish(&mut files)?;
    }
    Ok(Staged::new(files, event))
}
