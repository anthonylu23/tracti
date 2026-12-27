//! Append under the caller's publication lock. Replayed ranges can overlap
//! a longer prefix, even if two clients use different chunk sizes.
use std::{
    fs::File,
    io::{self, Read, Seek, SeekFrom, Write},
};
pub(crate) fn append(file: &mut File, offset: u64, data: &[u8], last: bool) -> io::Result<bool> {
    let size = file.metadata()?.len();
    if offset > size || (last && offset + (data.len() as u64) < size) {
        return Ok(false);
    }
    let overlap = (size - offset).min(data.len() as u64) as usize;
    file.seek(SeekFrom::Start(offset))?;
    if overlap > 0 {
        let mut prefix = vec![0; overlap];
        file.read_exact(&mut prefix)?;
        if prefix != data[..overlap] {
            return Ok(false);
        }
    }
    file.write_all(&data[overlap..])?;
    Ok(true)
}
