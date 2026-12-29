use aligned::Aligned;

#[cfg(feature = "alloc")]
use alloc::{string::String, vec, vec::Vec};

use super::fat::END_OF_CHAIN;
use crate::timestamp::{EncodedTimestamp, Timestamp};

use super::{
    BlockDevice,
    allocation::{AllocatedRun, SearchPolicy, StoredChain},
    bisync,
    directory_entry::{
        DirSetWriter,
        DirectoryEntryChain,
        FileAttributes,
        FileDirEntry,
        GeneralSecondaryFlags,
        Location,
        RawDirEntry,
        StreamExtensionDirEntry, //update_checksum,
    },
    error::ExFatError,
    file_system::{ExFatResult, FileSystem},
    utils::split_path,
};

#[derive(Copy, Clone, Debug, Default)]
pub struct OpenOptions {
    pub read: bool,
    pub write: bool,
    pub append: bool,
    pub truncate: bool,
    pub create: bool,
    pub create_new: bool,
}

pub(crate) const NO_CLUSTER_ID: u32 = 0;
pub(crate) const DEFAULT_TOUCHED_SECTORS: usize = 6;

impl OpenOptions {
    pub const fn new() -> Self {
        Self {
            read: false,
            write: false,
            append: false,
            truncate: false,
            create: false,
            create_new: false,
        }
    }

    /// Set option for read access
    ///
    /// If read it true the file should be readable if opened
    pub const fn read(mut self, read: bool) -> Self {
        self.read = read;
        self
    }

    /// Set option for write access
    ///
    /// If write is true the file should be writable if opened
    pub const fn write(mut self, write: bool) -> Self {
        self.write = write;
        self
    }

    /// Sets the option for append mode
    ///
    /// If append is true then writes will append to a file instead of overwriting its contents
    /// Setting `.write(true).append(true)` has the same affect as only setting `.append(true)`
    /// This option does not create a file if it does not exist, use create or create_new for that
    pub const fn append(mut self, append: bool) -> Self {
        self.append = append;
        self
    }

    /// Sets the option to truncate the previous file
    ///
    /// If truncate is true, opening the file will truncate the file length to 0 if it already exists.
    /// The file must be opened with `.write(true)` for this to work.
    pub const fn truncate(mut self, truncate: bool) -> Self {
        self.truncate = truncate;
        self
    }

    /// Sets the option to create a new file or simply open it if it already exists
    ///
    /// In order for the file to be created either `.write(true)` or `.append(true)` must be used.
    /// Calling `.create()` without `.write()` or `append()` will return an error on open
    pub const fn create(mut self, create: bool) -> Self {
        self.create = create;
        self
    }

    /// Sets the option to create a new file and failing if it already exists
    ///
    /// In order for the file to be created either `.write(true)` or `.append(true)` must be used.
    /// If true `.create()` and `.truncate()` are ignored
    pub const fn create_new(mut self, create_new: bool) -> Self {
        self.create_new = create_new;
        self
    }
}

#[derive(Debug, Clone)]
pub(crate) struct FileDetails {
    pub first_cluster: u32,
    pub data_length: u64,
    pub valid_data_length: u64, // number of valid bytes in the file (reads past valid_data_length should return zeros)
    pub attributes: FileAttributes,
    pub location: Location,
    pub flags: GeneralSecondaryFlags,
    pub secondary_count: u8,
    pub created: EncodedTimestamp,
    pub modified: EncodedTimestamp,
    pub accessed: EncodedTimestamp,
}

#[cfg(feature = "defmt")]
impl defmt::Format for FileDetails {
    fn format(&self, f: defmt::Formatter) {
        defmt::write!(
            f,
            "FileDetails {{ first_cluster: {=u32}, data_length: {=u64}, valid_data_length: {=u64}, attributes: {}, location: {}, flags: {}, secondary_count: {=u8} }}",
            self.first_cluster,
            self.data_length,
            self.valid_data_length,
            self.attributes,
            self.location,
            self.flags,
            self.secondary_count,
        );
    }
}

#[derive(Debug)]
pub struct Metadata {
    pub(crate) details: FileDetails,
}

#[allow(async_fn_in_trait)]
pub(crate) trait Touched {
    fn insert(&mut self, touched: TouchedSector);

    #[bisync]
    async fn flush<D, const SIZE: usize, const N: usize>(
        &mut self,
        fs: &mut FileSystem<D, SIZE, N>,
    ) -> ExFatResult<(), D, SIZE>
    where
        D: BlockDevice<SIZE>;

    fn sort(&mut self);
}

#[derive(Debug)]
pub(crate) struct FileDirty<const N: usize = DEFAULT_TOUCHED_SECTORS> {
    sectors: heapless::Vec<TouchedSector, N>,
    overflowed: bool,
    is_dir_entry_dirty: bool,
}

impl FileDirty {
    pub fn new() -> Self {
        Self {
            sectors: heapless::Vec::new(),
            overflowed: false,
            is_dir_entry_dirty: false,
        }
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) enum TouchedKind {
    Data,
    Fat,
    Bitmap,
    Dir,
    #[default]
    None,
}

impl TouchedKind {
    fn rank(&self) -> u8 {
        match self {
            Self::Data => 0,
            Self::Bitmap => 1,
            Self::Fat => 2,
            Self::Dir => 3,
            Self::None => 4,
        }
    }
}

#[derive(Debug, Default)]
pub(crate) struct TouchedSector {
    kind: TouchedKind,
    sector: u32,
}

impl TouchedSector {
    pub fn new(kind: TouchedKind, sector: u32) -> Self {
        Self { kind, sector }
    }
}

impl<const NUM_SECTORS: usize> Touched for FileDirty<NUM_SECTORS> {
    fn insert(&mut self, touched: TouchedSector) {
        if self
            .sectors
            .iter()
            .find(|x| x.sector == touched.sector)
            .is_none()
            && self.sectors.push(touched).is_err()
        {
            self.overflowed = true;
        }
    }

    #[bisync]
    async fn flush<D, const SIZE: usize, const N: usize>(
        &mut self,
        fs: &mut FileSystem<D, SIZE, N>,
    ) -> ExFatResult<(), D, SIZE>
    where
        D: BlockDevice<SIZE>,
    {
        if self.overflowed {
            fs.fat.flush(&mut fs.dev).await?;
            fs.allocator.flush(&mut fs.dev).await?;
            fs.data_blocks.flush(&mut fs.dev).await?;
        } else {
            // make sure we save in the following order: Data, Bitmap, Fat, Dir
            self.sort();
            for item in &self.sectors {
                match item.kind {
                    TouchedKind::Bitmap => {
                        fs.allocator.flush_sector(&mut fs.dev, item.sector).await?
                    }
                    TouchedKind::Fat => fs.fat.flush_sector(&mut fs.dev, item.sector).await?,
                    TouchedKind::Data | TouchedKind::Dir => {
                        fs.data_blocks
                            .flush_sector(&mut fs.dev, item.sector)
                            .await?
                    }
                    TouchedKind::None => {
                        // ignore
                    }
                }
            }
        }

        self.sectors.clear();
        self.overflowed = false;
        self.is_dir_entry_dirty = false;
        Ok(())
    }

    fn sort(&mut self) {
        self.sectors
            .sort_unstable_by_key(|x| (x.kind.rank(), x.sector));
    }
}

impl Metadata {
    /// Size of the file in bytes
    pub fn len(&self) -> u64 {
        self.details.data_length
    }

    /// Returns true if the file contains zero bytes
    pub fn is_empty(&self) -> bool {
        self.details.data_length == 0
    }

    /// Returns true if the metadata is for a directory
    pub fn is_dir(&self) -> bool {
        self.details.attributes.contains(FileAttributes::Directory)
    }

    /// Returns true if the metadata is for a file (aka archive)
    pub fn is_file(&self) -> bool {
        self.details.attributes.contains(FileAttributes::Archive)
    }

    /// Returns true if the file is marked read-only
    pub fn is_read_only(&self) -> bool {
        self.details.attributes.contains(FileAttributes::ReadOnly)
    }

    /// Returns true if the file is marked hidden
    pub fn is_hidden(&self) -> bool {
        self.details.attributes.contains(FileAttributes::Hidden)
    }

    /// Returns true if the file is marked system
    pub fn is_system(&self) -> bool {
        self.details.attributes.contains(FileAttributes::System)
    }

    /// Returns the created timestamp of the file or directory
    pub fn created(&self) -> Timestamp {
        Timestamp::decode(self.details.created)
    }

    // Returns the last accessed timestamp of the file or directory (if the file system recorded it which this one doesn't)
    pub fn accessed(&self) -> Timestamp {
        Timestamp::decode(self.details.accessed)
    }

    // Returns the last modified timestamp of the file or directory
    pub fn modified(&self) -> Timestamp {
        Timestamp::decode(self.details.modified)
    }
}

pub struct File {
    pub(crate) details: FileDetails,
    current_cluster: u32,
    remaining_bytes_in_cluster: u32,
    cursor: u64,
    open_options: OpenOptions,
    chain: StoredChain,
    touched: FileDirty<DEFAULT_TOUCHED_SECTORS>,
}

impl File {
    pub(crate) fn new(
        file_details: &FileDetails,
        cluster_id: u32,
        cluster_length: u32,
        open_options: OpenOptions,
        chain: StoredChain,
    ) -> Self {
        let cursor = if open_options.append {
            file_details.valid_data_length
        } else {
            0
        };

        let remaining_bytes_in_cluster = match &chain {
            StoredChain::Empty => 0,
            _ => cluster_length - (cursor % cluster_length as u64) as u32,
        };

        Self {
            details: file_details.clone(),
            current_cluster: cluster_id,
            remaining_bytes_in_cluster,
            cursor,
            open_options,
            chain,
            touched: FileDirty::new(),
        }
    }

    /// Gets the metadata about the file
    pub fn metadata(&self) -> Metadata {
        Metadata {
            details: self.details.clone(),
        }
    }

    #[bisync]
    pub async fn flush<D, const SIZE: usize, const N: usize>(
        &mut self,
        fs: &mut FileSystem<D, SIZE, N>,
    ) -> ExFatResult<(), D, SIZE>
    where
        D: BlockDevice<SIZE>,
    {
        // check if we need to update the file directory entry
        if self.touched.is_dir_entry_dirty {
            let mut chain = DirectoryEntryChain::new_from_file_details(&self.details, &fs.fs);
            let mut counter = 0;
            let mut dir_set_writer = DirSetWriter::new(self.details.location);
            let mut file_dir: Option<RawDirEntry> = None;

            while let Some((dir_entry, _location)) = chain.next(fs).await? {
                match counter {
                    0 => {
                        // file dir
                        let mut file_dir_entry = FileDirEntry::from(dir_entry);
                        let timestamp = fs.get_current_timestamp();
                        file_dir_entry.last_modified_timestamp = timestamp.packed;
                        file_dir_entry.last_modified_10ms_increment = timestamp.increment_10ms;
                        file_dir_entry.last_modified_utc_offset = timestamp.utc_offset;
                        file_dir_entry.last_accessed_timestamp = timestamp.packed;
                        file_dir_entry.last_accessed_utc_offset = timestamp.utc_offset;
                        let raw = file_dir_entry.serialize();
                        dir_set_writer
                            .add(fs, &mut self.touched, &raw, true)
                            .await?;
                        file_dir = Some(raw);
                    }
                    1 => {
                        // stream ext
                        let mut stream_ext: StreamExtensionDirEntry = dir_entry.into();
                        stream_ext.first_cluster = match &self.chain {
                            StoredChain::Empty => NO_CLUSTER_ID,
                            StoredChain::Contiguous {
                                first,
                                cluster_count: _cluster_count,
                            } => *first,
                            StoredChain::Fat {
                                first,
                                last: _last,
                                cluster_count: _cluster_count,
                            } => *first,
                        };
                        stream_ext.data_length = self.details.data_length;
                        stream_ext.valid_data_length = self.details.valid_data_length;
                        stream_ext.general_secondary_flags = self.details.flags;

                        dir_set_writer
                            .add(fs, &mut self.touched, &stream_ext.serialize(), false)
                            .await?;
                    }
                    _ => {
                        // file name
                        dir_set_writer.add_no_write::<SIZE>(dir_entry, false);
                    }
                }
                counter += 1;
            }

            if let Some(file_dir) = file_dir {
                // writes the checksum
                dir_set_writer
                    .finish(fs, &mut self.touched, &file_dir)
                    .await?;
            }
        }

        self.touched.flush(fs).await?;

        Ok(())
    }

    #[bisync]
    pub async fn close<D, const SIZE: usize, const N: usize>(
        mut self,
        fs: &mut FileSystem<D, SIZE, N>,
    ) -> ExFatResult<(), D, SIZE>
    where
        D: BlockDevice<SIZE>,
    {
        self.flush(fs).await?;
        Ok(())
    }

    /// Read bytes from file into buf and return the number of bytes read
    ///
    /// Read begins at the cursor position and ends at the lesser of the buf or file length
    #[bisync]
    pub async fn read<D, const SIZE: usize, const N: usize>(
        &mut self,
        fs: &mut FileSystem<D, SIZE, N>,
        buf: &mut [u8],
    ) -> ExFatResult<Option<usize>, D, SIZE>
    where
        D: BlockDevice<SIZE>,
    {
        fs.mount().await?;
        if !self.open_options.read {
            return Err(ExFatError::ReadNotEnabled);
        }

        // check for end of file
        if self.eof() {
            return Ok(None);
        }

        // check if the user passed an empty buffer
        if buf.is_empty() {
            return Ok(Some(0));
        }

        let mut bytes_read = 0;

        loop {
            let file_remainder = self.details.data_length.saturating_sub(self.cursor);
            let valid_remainder = self.details.valid_data_length.saturating_sub(self.cursor);

            self.next_cluster_if_required(fs).await?;
            let cluster_id = self.current_cluster;
            let cluster_offset = self.get_cluster_offset(fs);
            let start_sector_id = fs.fs.get_heap_sector_id::<D, SIZE>(cluster_id)?;
            let sector_id = start_sector_id + cluster_offset / SIZE as u32;
            let sector_offset = cluster_offset as usize % SIZE;
            let remainder_in_sector = SIZE - sector_offset;

            // calculate max num bytes we can read
            let mut chunk_bytes = (remainder_in_sector as u64)
                .min(file_remainder)
                .min((buf.len() - bytes_read) as u64) as usize;

            if valid_remainder > 0 {
                chunk_bytes = chunk_bytes.min(valid_remainder as usize);
                // read a single sector and copy the bytes into the user supplied buffer
                let slot = fs.data_blocks.read(sector_id, &mut fs.dev).await?;
                buf[bytes_read..bytes_read + chunk_bytes]
                    .copy_from_slice(&slot.as_slice()[sector_offset..sector_offset + chunk_bytes]);
            } else {
                // the exfat spec allows the user to read past the valid data length in the file
                // in that case we need to fill the buffer with zeros instead of what is actually on disk
                buf[bytes_read..bytes_read + chunk_bytes].fill(0);
            }

            self.move_file_cursor(chunk_bytes);
            bytes_read += chunk_bytes;

            if bytes_read == buf.len() || self.eof() {
                return Ok(Some(bytes_read));
            }
        }
    }

    /// Read all bytes from file into the buffer, appending them onto the end of buf and returning the number of bytes read.
    ///
    /// This behaves the same way the Rust std library equivalent function works
    /// If you only want the buf to contain file bytes then pass in an empty buf (length zero)
    /// If you pass in a non zero length buf the file bytes will be appended onto the end of the buf
    /// If you want to pass in preallocated memory then you are free to set the capacity of the buf passed in
    /// and the file will be copied from position 0 in the buf (if it is length 0)
    ///
    /// Exfat has the concept of valid_data_length which is less than or equal to data_length.
    /// Read_to_end will read up to data_length and pad with zeros after valid_data_length
    #[cfg(feature = "alloc")]
    #[bisync]
    pub async fn read_to_end<D, const SIZE: usize, const N: usize>(
        &mut self,
        fs: &mut FileSystem<D, SIZE, N>,
        buf: &mut Vec<u8>,
    ) -> ExFatResult<usize, D, SIZE>
    where
        D: BlockDevice<SIZE>,
    {
        fs.mount().await?;

        let len = self.details.data_length.saturating_sub(self.cursor) as usize;
        let start = buf.len();
        buf.resize(start + len, 0);
        let filled = self.read_to_end_inner(fs, &mut buf[start..]).await?;
        buf.truncate(start + filled); // no-op unless an early EOF was encountered
        Ok(filled)
    }

    /// Read all valid bytes from file and interprets them as a utf8 encoded string
    #[cfg(feature = "alloc")]
    #[bisync]
    pub async fn read_to_string<D, const SIZE: usize, const N: usize>(
        &mut self,
        fs: &mut FileSystem<D, SIZE, N>,
    ) -> ExFatResult<String, D, SIZE>
    where
        D: BlockDevice<SIZE>,
    {
        fs.mount().await?;

        // this differs from read_to_end because we don't want zero padded files
        // as this would give us null strings at the end of the file. Therefore we use valid_data_length
        let len = self.details.valid_data_length.saturating_sub(self.cursor) as usize;
        let mut buf = vec![0u8; len];
        let filled = self.read_to_end_inner(fs, &mut buf).await?;
        let decoded = core::str::from_utf8(&buf[..filled])
            .map_err(|_| ExFatError::Utf8Error)?
            .into();
        Ok(decoded)
    }

    #[bisync]
    #[cfg(feature = "alloc")]
    async fn read_to_end_inner<D, const SIZE: usize, const N: usize>(
        &mut self,
        fs: &mut FileSystem<D, SIZE, N>,
        buf: &mut [u8],
    ) -> ExFatResult<usize, D, SIZE>
    where
        D: BlockDevice<SIZE>,
    {
        if !self.open_options.read {
            return Err(ExFatError::ReadNotEnabled);
        }

        let mut filled = 0;
        while filled < buf.len() {
            match self.read(fs, &mut buf[filled..]).await? {
                Some(n) if n > 0 => filled += n,
                _ => break, // unexpected EOF
            }
        }

        Ok(filled)
    }

    fn should_convert_to_fat_chain(&self, run: &AllocatedRun) -> bool {
        match &self.chain {
            StoredChain::Empty => false,
            StoredChain::Contiguous {
                first,
                cluster_count: len,
            } => {
                let no_fat_chain = self
                    .details
                    .flags
                    .contains(GeneralSecondaryFlags::NoFatChain);

                no_fat_chain && (first + len) != run.first_cluster
            }
            StoredChain::Fat {
                first: _first,
                last: _last,
                cluster_count: _len,
            } => false,
        }
    }

    #[bisync]
    async fn update_chain<D, const SIZE: usize, const N: usize>(
        &mut self,
        fs: &mut FileSystem<D, SIZE, N>,
        run: &AllocatedRun,
    ) -> ExFatResult<(), D, SIZE>
    where
        D: BlockDevice<SIZE>,
    {
        if self.should_convert_to_fat_chain(run) {
            self.convert_file_to_fat_chain_if_required(fs).await?;
        }

        let has_fat_chain = !self
            .details
            .flags
            .contains(GeneralSecondaryFlags::NoFatChain);

        if has_fat_chain {
            // we cannot use self.current_cluster because the cursor may not be at the end of the file
            let mut prev_cluster = match &self.chain {
                StoredChain::Empty => None,
                StoredChain::Contiguous {
                    first,
                    cluster_count,
                } => Some(first + cluster_count - 1),
                StoredChain::Fat { last, .. } => Some(*last),
            };

            for next_cluster in run.first_cluster..run.first_cluster + run.cluster_count {
                if let Some(prev_cluster) = prev_cluster {
                    fs.fat
                        .set(&mut fs.dev, &mut self.touched, prev_cluster, next_cluster)
                        .await?;
                }

                prev_cluster = Some(next_cluster);
            }

            let last = run.first_cluster + run.cluster_count - 1;
            fs.fat
                .set(&mut fs.dev, &mut self.touched, last, END_OF_CHAIN)
                .await?;
        }

        let old_chain = self.chain.clone();

        match old_chain {
            StoredChain::Empty => {
                self.chain = StoredChain::Contiguous {
                    first: run.first_cluster,
                    cluster_count: run.cluster_count,
                };
                self.current_cluster = run.first_cluster;
                self.remaining_bytes_in_cluster = fs.fs.cluster_length;
            }
            StoredChain::Contiguous {
                first,
                cluster_count,
            } => {
                if has_fat_chain {
                    self.chain = StoredChain::Fat {
                        first,
                        last: run.first_cluster + run.cluster_count - 1,
                        cluster_count: cluster_count + run.cluster_count,
                    };
                } else {
                    self.chain = StoredChain::Contiguous {
                        first,
                        cluster_count: cluster_count + run.cluster_count,
                    }
                }
            }
            StoredChain::Fat {
                first,
                last: _last,
                cluster_count,
            } => {
                self.chain = StoredChain::Fat {
                    first,
                    last: run.first_cluster + run.cluster_count - 1,
                    cluster_count: cluster_count + run.cluster_count,
                }
            }
        }
        Ok(())
    }

    #[bisync]
    async fn allocate_clusters_for<D, const SIZE: usize, const N: usize>(
        &mut self,
        fs: &mut FileSystem<D, SIZE, N>,
        num_bytes: usize,
    ) -> ExFatResult<(), D, SIZE>
    where
        D: BlockDevice<SIZE>,
    {
        let mut cluster_count = num_bytes.div_ceil(fs.fs.cluster_length as usize) as u32;

        loop {
            let run = fs
                .allocator
                .allocate(&mut fs.dev, &mut self.touched, &self.chain, cluster_count)
                .await?;
            self.update_chain(fs, &run).await?;
            cluster_count -= run.cluster_count;

            if cluster_count == 0 {
                return Ok(());
            }
        }
    }

    #[bisync]
    async fn next_cluster_if_required<D, const SIZE: usize, const N: usize>(
        &mut self,
        fs: &mut FileSystem<D, SIZE, N>,
    ) -> ExFatResult<(), D, SIZE>
    where
        D: BlockDevice<SIZE>,
    {
        if self.remaining_bytes_in_cluster == 0 {
            self.current_cluster = self.next_cursor_id(fs).await?;
            self.remaining_bytes_in_cluster = fs.fs.cluster_length;
        }

        Ok(())
    }

    /// Writes all bytes from buf into the file from the file cursor position
    ///
    /// This function will automatically increase the length of the file if necessary
    #[bisync]
    pub async fn write<D, const SIZE: usize, const N: usize>(
        &mut self,
        fs: &mut FileSystem<D, SIZE, N>,
        buf: &[u8],
    ) -> ExFatResult<(), D, SIZE>
    where
        D: BlockDevice<SIZE>,
    {
        if buf.is_empty() {
            return Ok(());
        }

        fs.mount().await?;
        if !self.open_options.write {
            return Err(ExFatError::WriteNotEnabled);
        }

        let data_length = self.details.data_length;

        // allocate new clusters if required
        // be aware that we may be somewhere in the middle of the file (the cursor may not be eof)
        let cluster_length = fs.fs.cluster_length as u64;
        let capacity = data_length.div_ceil(cluster_length) * cluster_length;
        let end_of_write = self.cursor + buf.len() as u64;
        if end_of_write > capacity {
            self.allocate_clusters_for(fs, (end_of_write - capacity) as usize)
                .await?;
        }

        self.update_data_length(buf.len());

        // write the first sector (could be partially full)
        self.next_cluster_if_required(fs).await?;
        let len = self.write_partial_sector(fs, buf).await?;

        // if there are still more bytes to write
        if len < buf.len() {
            let start_index = len;
            let mut aligned = Aligned([0u8; SIZE]);
            let (blocks, remainder) = buf[start_index..].as_chunks::<SIZE>();

            // write full sectors
            for block in blocks {
                aligned.copy_from_slice(block);
                self.next_cluster_if_required(fs).await?;
                let sector_id = self.get_current_sector_id(fs)?;
                fs.data_blocks
                    .write(&mut fs.dev, sector_id, &aligned)
                    .await?;
                self.move_file_cursor(block.len());
            }

            // write the last sector (could be partially full)
            let _len = self.write_partial_sector(fs, remainder).await?;
        }

        Ok(())
    }

    fn update_remaining_bytes_in_cluster<D, const SIZE: usize, const N: usize>(
        &mut self,
        fs: &FileSystem<D, SIZE, N>,
    ) where
        D: BlockDevice<SIZE>,
    {
        self.remaining_bytes_in_cluster =
            fs.fs.cluster_length - (self.cursor % fs.fs.cluster_length as u64) as u32
    }

    /// Seek to an offset, in bytes, in the file
    #[bisync]
    pub async fn seek<D, const SIZE: usize, const N: usize>(
        &mut self,
        fs: &mut FileSystem<D, SIZE, N>,
        cursor: u64,
    ) -> ExFatResult<(), D, SIZE>
    where
        D: BlockDevice<SIZE>,
    {
        fs.mount().await?;
        if cursor > self.details.valid_data_length {
            return Err(ExFatError::SeekOutOfRange);
        }

        self.cursor = cursor;
        let num_clusters = (cursor / fs.fs.cluster_length as u64) as u32;
        match self.chain {
            StoredChain::Empty => {
                self.current_cluster = self.details.first_cluster;
                self.remaining_bytes_in_cluster = 0;
            }
            StoredChain::Contiguous {
                first,
                cluster_count: _cluster_count,
            } => {
                self.current_cluster = first + num_clusters;
                self.update_remaining_bytes_in_cluster(fs);
            }
            StoredChain::Fat {
                first,
                last: _last,
                cluster_count: _cluster_count,
            } => {
                let mut cluster_id = first;
                for _ in 0..num_clusters {
                    match fs
                        .fat
                        .next_cluster_in_fat_chain(cluster_id, &mut fs.dev)
                        .await?
                    {
                        Some(cluster_id_next) => cluster_id = cluster_id_next,
                        None => return Err(ExFatError::EndOfFatChain),
                    }
                }

                self.current_cluster = cluster_id;
                self.update_remaining_bytes_in_cluster(fs);
            }
        }

        Ok(())
    }

    /// Copies a file from one file to another
    ///
    /// If directories in the to_path do not exist they will be created
    /// File attributes will also be copied but timestamps will be new
    #[bisync]
    pub(crate) async fn copy_to<D, const SIZE: usize, const N: usize>(
        &mut self,
        fs: &mut FileSystem<D, SIZE, N>,
        to_path: &str,
    ) -> ExFatResult<(), D, SIZE>
    where
        D: BlockDevice<SIZE>,
    {
        let (dir_path, file_or_dir_name) = split_path(to_path);
        let num_clusters = self.num_clusters(fs);

        let run = fs
            .allocator
            .find_free_clusters(&mut fs.dev, None, num_clusters, SearchPolicy::LongestRun)
            .await?;

        if run.cluster_count != num_clusters {
            // TODO: writing to a file using the fat chain is not yet supported
            // for now just return the error below
            return Err(ExFatError::DiskFull);
        }

        // find directory or recursively create it if it does not already exist
        let directory_cluster_id = fs
            .get_or_create_directory(&mut self.touched, dir_path)
            .await?;

        let flags = GeneralSecondaryFlags::AllocationPossible | GeneralSecondaryFlags::NoFatChain;

        fs.create_file_dir_entry_at(
            &mut self.touched,
            file_or_dir_name,
            directory_cluster_id,
            run.first_cluster,
            self.details.attributes,
            flags,
            self.details.valid_data_length,
            self.details.data_length,
        )
        .await?;

        fs.allocator
            .mark_allocated(&mut fs.dev, &mut self.touched, &run, true)
            .await?;

        let mut sector_id = fs.fs.get_heap_sector_id::<D, SIZE>(run.first_cluster)?;
        let mut buf = Aligned([0u8; SIZE]);

        while let Some(_len) = self.read(fs, buf.as_mut_slice()).await? {
            fs.data_blocks.write(&mut fs.dev, sector_id, &buf).await?;
            sector_id += 1;
        }

        Ok(())
    }

    fn update_data_length(&mut self, num_bytes: usize) {
        let valid_data_length =
            (self.cursor + num_bytes as u64).max(self.details.valid_data_length);
        self.details.data_length = valid_data_length.max(self.details.data_length);
        self.details.valid_data_length = valid_data_length;
        self.touched.is_dir_entry_dirty = true;
    }

    fn get_current_sector_id<D, const SIZE: usize, const N: usize>(
        &self,
        fs: &mut FileSystem<D, SIZE, N>,
    ) -> ExFatResult<u32, D, SIZE>
    where
        D: BlockDevice<SIZE>,
    {
        let cluster_offset_bytes = self.cursor % fs.fs.cluster_length as u64;
        let start_sector_id = fs.fs.get_heap_sector_id::<D, SIZE>(self.current_cluster)?;
        let sector_id = start_sector_id + cluster_offset_bytes as u32 / SIZE as u32;
        Ok(sector_id)
    }

    fn num_clusters<D, const SIZE: usize, const N: usize>(
        &self,
        fs: &mut FileSystem<D, SIZE, N>,
    ) -> u32
    where
        D: BlockDevice<SIZE>,
    {
        self.details
            .data_length
            .div_ceil(fs.fs.cluster_length as u64) as u32
    }

    /// helps to convert a file that had no_fat_chain to one with a fat chain
    #[bisync]
    async fn convert_file_to_fat_chain_if_required<D, const SIZE: usize, const N: usize>(
        &mut self,
        fs: &mut FileSystem<D, SIZE, N>,
    ) -> ExFatResult<(), D, SIZE>
    where
        D: BlockDevice<SIZE>,
    {
        if self
            .details
            .flags
            .contains(GeneralSecondaryFlags::NoFatChain)
        {
            // unset the no_fat_chain flag
            self.details
                .flags
                .set(GeneralSecondaryFlags::NoFatChain, false);
            self.touched.is_dir_entry_dirty = true;

            // note that we cannot use current_cluster here because the cursor may not be at the end of the file
            match self.chain {
                StoredChain::Contiguous {
                    first,
                    cluster_count,
                } => {
                    let tail = first + cluster_count - 1;
                    for cluster_id in first..tail {
                        fs.fat
                            .set(&mut fs.dev, &mut self.touched, cluster_id, cluster_id + 1)
                            .await?;
                    }
                }
                _ => return Ok(()),
            }
        }

        Ok(())
    }

    #[bisync]
    async fn write_partial_sector<D, const SIZE: usize, const N: usize>(
        &mut self,
        fs: &mut FileSystem<D, SIZE, N>,
        buf: &[u8],
    ) -> ExFatResult<usize, D, SIZE>
    where
        D: BlockDevice<SIZE>,
    {
        if buf.is_empty() {
            return Ok(0);
        }

        let start_index = (self.cursor % SIZE as u64) as usize;
        let end_index = SIZE.min(start_index + buf.len());
        let sector_id = self.get_current_sector_id(fs)?;

        // for the first block, if the write does not start on a block boundary
        // we need to read the existing sector and add in the bit we want to write
        // for max efficiency the user should write in block size chunks
        if start_index > 0 || end_index < SIZE {
            let slot = fs.data_blocks.read_mut(sector_id, &mut fs.dev).await?;
            let len = end_index - start_index;
            slot.as_mut_slice()[start_index..end_index].copy_from_slice(&buf[..len]);
            self.touched
                .insert(TouchedSector::new(TouchedKind::Data, sector_id));
            self.move_file_cursor(len);
            return Ok(len);
        }

        Ok(0)
    }

    fn get_cluster_offset<D, const SIZE: usize, const N: usize>(
        &self,
        fs: &mut FileSystem<D, SIZE, N>,
    ) -> u32
    where
        D: BlockDevice<SIZE>,
    {
        (self.cursor % fs.fs.cluster_length as u64) as u32
    }

    // end of file
    fn eof(&self) -> bool {
        self.cursor >= self.details.data_length
    }

    fn move_file_cursor(&mut self, num_bytes: usize) {
        self.cursor += num_bytes as u64;
        self.remaining_bytes_in_cluster -= num_bytes as u32;
    }

    #[bisync]
    async fn next_cursor_id<D, const SIZE: usize, const N: usize>(
        &mut self,
        fs: &mut FileSystem<D, SIZE, N>,
    ) -> ExFatResult<u32, D, SIZE>
    where
        D: BlockDevice<SIZE>,
    {
        match self.chain {
            StoredChain::Empty => Err(ExFatError::EndOfFatChain),
            StoredChain::Contiguous {
                first,
                cluster_count,
            } => {
                let cursor_id = self.current_cluster + 1;
                if (first..first + cluster_count).contains(&cursor_id) {
                    Ok(cursor_id)
                } else {
                    Err(ExFatError::EndOfFatChain)
                }
            }
            StoredChain::Fat {
                first: _first,
                last: _last,
                cluster_count: _len,
            } => {
                match fs
                    .fat
                    .next_cluster_in_fat_chain(self.current_cluster, &mut fs.dev)
                    .await?
                {
                    Some(cluster_id) => Ok(cluster_id),
                    None => Err(ExFatError::EndOfFatChain),
                }
            }
        }
    }
}

#[allow(unused)]
#[cfg(test)]
mod tests {
    use super::super::only_sync;
    use super::*;
    use crate::test_utils::{empty_fs, read_file};

    #[only_sync]
    #[test]
    fn fragmented_write_terminates_fat_chain_correctly() {
        // arrange that cluster 4 is already allocated before we start writing to cluster 3
        // the plan is to write to fill up cluster 3 and 5 as a result
        let mut fs = empty_fs();
        fs.fat.start_of_fat_sector = Some(400);
        let cluster_len = fs.fs.cluster_length as usize;
        fs.dev.blocks[1][0] |= 0b0000_0100; // mark cluster 4 as allocated

        // act - make two writes which will trigger the creation of a fragmented file
        let create = OpenOptions::new().create(true).write(true);
        let mut file = fs.open("fragmented.txt", create).unwrap();
        file.write(&mut fs, &vec![0xAA; cluster_len]).unwrap(); // fill cluster 3
        file.write(&mut fs, &vec![0xBB; cluster_len]).unwrap(); // forces jump to cluster 5
        file.close(&mut fs).unwrap();

        // assert that the fat table is correct
        let fat = &fs.dev.blocks[400];
        assert_eq!(
            &fat[3 * 4..3 * 4 + 4],
            &5u32.to_le_bytes(),
            "cluster 3 -> 5"
        );
        assert_eq!(
            &fat[5 * 4..5 * 4 + 4],
            &0xFFFF_FFFFu32.to_le_bytes(),
            "cluster 5 -> END_OF_CHAIN"
        );

        // assert that the entire file can be read correctly
        let options = OpenOptions::new().read(true);
        let mut file = fs.open("fragmented.txt", options).unwrap();
        let mut buf = vec![0u8; 2 * cluster_len];
        file.read(&mut fs, &mut buf).unwrap();
        assert!(
            buf[..cluster_len].iter().all(|&b| b == 0xAA)
                && buf[cluster_len..].iter().all(|&b| b == 0xBB)
        );
    }

    #[only_sync]
    #[test]
    fn flush_without_changes_does_not_rewrite_dir_entry() {
        let mut fs = empty_fs();
        let create = OpenOptions::new().create(true).write(true);
        let mut file = fs.open("hello.txt", create).unwrap();
        file.write(&mut fs, b"foo").unwrap();
        file.flush(&mut fs).unwrap();
        let write_count = fs.dev.write_count;

        // check if the write count changes after another flush (that should do nothing)
        file.flush(&mut fs).unwrap();
        assert_eq!(
            fs.dev.write_count, write_count,
            "flush without changes should not write dir entries"
        );

        file.write(&mut fs, b"bla").unwrap();
        file.flush(&mut fs).unwrap();
        assert!(
            fs.dev.write_count > write_count,
            "flush after write should save dir entry"
        );
        file.close(&mut fs).unwrap();
    }

    #[only_sync]
    #[test]
    fn overwrite_in_place_does_not_allocate() {
        let mut fs = empty_fs();
        let cl = fs.fs.cluster_length as usize;
        let create = OpenOptions::new().create(true).write(true);
        let mut file = fs.open("a.bin", create).unwrap();
        file.write(&mut fs, &vec![0xAA; cl]).unwrap(); // fills cluster 3 exactly
        file.close(&mut fs).unwrap();
        let bitmap_before = fs.dev.blocks[1][0];

        let rw = OpenOptions::new().read(true).write(true);
        let mut file = fs.open("a.bin", rw).unwrap();
        file.write(&mut fs, &vec![0xBB; cl]).unwrap(); // full in-place overwrite
        file.close(&mut fs).unwrap();

        assert_eq!(
            fs.dev.blocks[1][0], bitmap_before,
            "in-place overwrite must not allocate clusters (bitmap {:#010b} was {:#010b})",
            fs.dev.blocks[1][0], bitmap_before,
        );
        let buf = read_file(&mut fs, "a.bin");
        assert_eq!(buf, vec![0xBB; cl]);
    }

    #[only_sync]
    #[test]
    fn overwrite_extending_past_eof_allocates_only_the_overhang() {
        let mut fs = empty_fs();
        let cl = fs.fs.cluster_length as usize;
        let create = OpenOptions::new().create(true).write(true);
        let mut file = fs.open("b.bin", create).unwrap();
        file.write(&mut fs, &vec![0xAA; cl]).unwrap();
        file.seek(&mut fs, (cl / 2) as u64).unwrap();
        file.write(&mut fs, &vec![0xBB; cl]).unwrap(); // needs one more cluster
        file.close(&mut fs).unwrap();

        assert_eq!(fs.dev.blocks[1][0], 0b0000_0111, "clusters 2,3,4 only");
        let data = read_file(&mut fs, "b.bin");
        assert_eq!(data.len(), cl + cl / 2);
        assert!(data[..cl / 2].iter().all(|&b| b == 0xAA));
        assert!(data[cl / 2..].iter().all(|&b| b == 0xBB));
    }

    #[only_sync]
    #[test]
    fn write_after_truncate_allocates_and_marks_the_bitmap() {
        let mut fs = empty_fs();
        let cl = fs.fs.cluster_length as usize;
        let create = OpenOptions::new().create(true).write(true);
        let mut file = fs.open("a.bin", create).unwrap();
        file.write(&mut fs, &vec![0xAA; cl]).unwrap();
        file.close(&mut fs).unwrap();

        let truncate = OpenOptions::new().write(true).truncate(true);
        let mut file = fs.open("a.bin", truncate).unwrap();
        file.write(&mut fs, b"hello").unwrap();
        file.close(&mut fs).unwrap();

        assert_eq!(
            fs.dev.blocks[1][0].count_ones(),
            2,
            "bitmap must show root + one data cluster, got {:#010b}",
            fs.dev.blocks[1][0]
        );

        let buf = read_file(&mut fs, "a.bin");
        assert_eq!(&buf, b"hello");
    }

    #[only_sync]
    #[cfg(feature = "alloc")]
    #[test]
    fn reading_a_write_only_file_fails_even_at_eof() {
        let mut fs = empty_fs();
        let create = OpenOptions::new().create(true).write(true);
        let mut file = fs.open("write_only.txt", create).unwrap();
        file.write(&mut fs, b"hello").unwrap();
        file.close(&mut fs).unwrap();

        // reopen file with cursor at the end
        let append = OpenOptions::new().write(true).append(true);
        let mut file = fs.open("write_only.txt", append).unwrap();

        // attempt to read to string should fail
        let result = file.read_to_string(&mut fs);
        assert!(
            matches!(result, Err(ExFatError::ReadNotEnabled)),
            "read_to_string on write-only handle should fail, got: {result:?}"
        );

        // attempt to read to buffer should fail
        let mut buf = Vec::new();
        let result = file.read_to_end(&mut fs, &mut buf);
        assert!(
            matches!(result, Err(ExFatError::ReadNotEnabled)),
            "read_to_end on write-only handle should fail, got: {result:?}"
        );

        // attempt to read to buffer should fail
        let result = file.read(&mut fs, &mut [0u8; 4]);
        assert!(
            matches!(result, Err(ExFatError::ReadNotEnabled)),
            "read on write-only handle should fail, got: {result:?}"
        );

        // attempt to read into empty buffer should fail
        let result = file.read(&mut fs, &mut []);
        assert!(
            matches!(result, Err(ExFatError::ReadNotEnabled)),
            "read on write-only handle should fail, got: {result:?}"
        );
    }

    #[only_sync]
    #[cfg(feature = "alloc")]
    #[test]
    fn allocated_reads() {
        let mut fs = empty_fs();
        let create = OpenOptions::new().create(true).write(true);
        let mut file = fs.open("temp.txt", create).unwrap();
        file.write(&mut fs, b"hello").unwrap();
        file.close(&mut fs).unwrap();

        // reopen file
        let read = OpenOptions::new().read(true);
        let mut file = fs.open("temp.txt", read).unwrap();

        // read to string
        let result = file.read_to_string(&mut fs).unwrap();
        assert_eq!(result, "hello");

        // reopen file
        let read = OpenOptions::new().read(true);
        let mut file = fs.open("temp.txt", read).unwrap();

        // read into buf
        let mut buf = Vec::new();
        let len = file.read_to_end(&mut fs, &mut buf).unwrap();
        assert_eq!(buf.len(), len);
        assert_eq!(len, 5);
        assert_eq!(&buf, b"hello");

        // cursor is already at the end, more reading returns zero bytes
        let mut buf = Vec::new();
        let len = file.read_to_end(&mut fs, &mut buf).unwrap();
        assert_eq!(len, 0);
    }
}
