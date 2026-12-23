//! Read-only access to a bbolt file, as written by the Go version.
//! https://github.com/etcd-io/bbolt: page.go, bucket.go and db.go.

use anyhow::{Context, Result, bail, ensure};
use std::{
    fs::{File, TryLockError},
    io::{ErrorKind, Read, Seek, SeekFrom},
    path::Path,
};

const MAGIC: u32 = 0xED0C_DAED;
const VERSION: u32 = 2;
const HEADER: usize = 16;
const ELEMENT: usize = 16;
const META: usize = 64;
const BRANCH: u16 = 1;
const LEAF: u16 = 2;
const NESTED: u32 = 1;
const MAX_DEPTH: usize = 64;

type Visit<'a> = &'a mut dyn FnMut(&[u8], &[u8], bool) -> Result<()>;

/// Integers have the byte order of the computer that wrote the file.
#[derive(Clone, Copy)]
struct Order {
    big: bool,
}

impl Order {
    fn bytes<const N: usize>(data: &[u8], at: usize) -> Result<[u8; N]> {
        let bytes = at.checked_add(N).and_then(|end| data.get(at..end));
        Ok(bytes.context("damaged bbolt page")?.try_into()?)
    }

    fn u16(self, data: &[u8], at: usize) -> Result<u16> {
        let bytes = Self::bytes(data, at)?;
        Ok(if self.big {
            u16::from_be_bytes(bytes)
        } else {
            u16::from_le_bytes(bytes)
        })
    }

    fn u32(self, data: &[u8], at: usize) -> Result<u32> {
        let bytes = Self::bytes(data, at)?;
        Ok(if self.big {
            u32::from_be_bytes(bytes)
        } else {
            u32::from_le_bytes(bytes)
        })
    }

    fn u64(self, data: &[u8], at: usize) -> Result<u64> {
        let bytes = Self::bytes(data, at)?;
        Ok(if self.big {
            u64::from_be_bytes(bytes)
        } else {
            u64::from_le_bytes(bytes)
        })
    }
}

struct Meta {
    order: Order,
    page_size: usize,
    root: u64,
    pages: u64,
    transaction: u64,
}

impl Meta {
    fn parse(data: &[u8]) -> Result<Self> {
        let order = [false, true]
            .map(|big| Order { big })
            .into_iter()
            .find(|order| order.u32(data, 0).is_ok_and(|magic| magic == MAGIC))
            .context("not a bbolt database")?;
        ensure!(order.u32(data, 4)? == VERSION, "unknown bbolt version");
        let sum = data[..56]
            .iter()
            .fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
                (hash ^ u64::from(*byte)).wrapping_mul(0x0100_0000_01b3)
            });
        ensure!(order.u64(data, 56)? == sum, "damaged bbolt header");
        let page_size = order.u32(data, 8)? as usize;
        ensure!(
            page_size.is_power_of_two() && (512..=1 << 24).contains(&page_size),
            "wrong bbolt page size"
        );
        Ok(Self {
            order,
            page_size,
            root: order.u64(data, 16)?,
            pages: order.u64(data, 40)?,
            transaction: order.u64(data, 48)?,
        })
    }
}

/// Location of a bucket: its root page, or the page itself for a small bucket
/// that bbolt stores inside the parent's value.
pub enum Bucket {
    Page(u64),
    Inline(Vec<u8>),
}

pub struct Bolt {
    file: File,
    size: u64,
    meta: Meta,
}

impl Bolt {
    pub fn open(path: &Path) -> Result<Self> {
        let mut file = File::open(path).with_context(|| format!("open {}", path.display()))?;
        // NUMParser holds an exclusive lock and reuses pages while it runs.
        match file.try_lock_shared() {
            Err(TryLockError::WouldBlock) => {
                bail!("{} is in use, stop NUMParser first", path.display())
            }
            Err(TryLockError::Error(e)) if e.kind() != ErrorKind::Unsupported => {
                return Err(e).with_context(|| format!("lock {}", path.display()));
            }
            _ => {}
        }
        let size = file.metadata()?.len();
        // The second header follows the first page. Its position is unknown if
        // the first header is damaged, so try every page size.
        let offsets = std::iter::once(0).chain((9..=24).map(|shift| 1_u64 << shift));
        let mut best: Option<Meta> = None;
        let mut failure = None;
        for offset in offsets {
            if offset + (HEADER + META) as u64 > size {
                break;
            }
            let mut data = [0; META];
            file.seek(SeekFrom::Start(offset + HEADER as u64))?;
            file.read_exact(&mut data)?;
            match Meta::parse(&data) {
                Ok(meta) if offset == 0 || offset == meta.page_size as u64 => {
                    if best
                        .as_ref()
                        .is_none_or(|old| old.transaction < meta.transaction)
                    {
                        best = Some(meta);
                    }
                }
                Ok(_) => {}
                Err(error) => failure = failure.or(Some(error)),
            }
        }
        let Some(meta) = best else {
            let error = failure.unwrap_or_else(|| anyhow::anyhow!("not a bbolt database"));
            return Err(error.context(format!("read {}", path.display())));
        };
        Ok(Self { file, size, meta })
    }

    /// One page together with its overflow pages.
    fn page(&mut self, id: u64) -> Result<Vec<u8>> {
        ensure!(id > 1 && id < self.meta.pages, "damaged bbolt page number");
        let page_size = self.meta.page_size as u64;
        let start = id.checked_mul(page_size).context("damaged bbolt page")?;
        self.file.seek(SeekFrom::Start(start))?;
        let mut data = vec![0; self.meta.page_size];
        self.file.read_exact(&mut data).context("truncated file")?;
        ensure!(self.meta.order.u64(&data, 0)? == id, "damaged bbolt page");
        let total = (u64::from(self.meta.order.u32(&data, 12)?) + 1) * page_size;
        ensure!(
            start.checked_add(total).is_some_and(|end| end <= self.size),
            "truncated file"
        );
        data.resize(total.try_into()?, 0);
        self.file.read_exact(&mut data[self.meta.page_size..])?;
        Ok(data)
    }

    /// Call `visit` for each entry, in key order, with a flag for nested buckets.
    fn walk(&mut self, bucket: &Bucket, visit: Visit<'_>) -> Result<()> {
        match bucket {
            Bucket::Inline(page) => {
                ensure!(
                    self.meta.order.u16(page, 8)? == LEAF,
                    "damaged bbolt bucket"
                );
                leaf(self.meta.order, page, visit)
            }
            Bucket::Page(id) => {
                let mut budget = self.meta.pages;
                self.tree(*id, 0, &mut budget, visit)
            }
        }
    }

    fn tree(&mut self, id: u64, depth: usize, budget: &mut u64, visit: Visit<'_>) -> Result<()> {
        // A damaged file may contain a cycle.
        ensure!(depth < MAX_DEPTH && *budget > 0, "damaged bbolt tree");
        *budget -= 1;
        let page = self.page(id)?;
        let order = self.meta.order;
        match order.u16(&page, 8)? {
            LEAF => leaf(order, &page, visit),
            BRANCH => {
                for i in 0..usize::from(order.u16(&page, 10)?) {
                    let child = order.u64(&page, HEADER + i * ELEMENT + 8)?;
                    self.tree(child, depth + 1, budget, visit)?;
                }
                Ok(())
            }
            _ => bail!("unexpected bbolt page type"),
        }
    }

    /// Follow nested bucket names from the root.
    pub fn bucket(&mut self, path: &[&str]) -> Result<Option<Bucket>> {
        let order = self.meta.order;
        let mut bucket = Bucket::Page(self.meta.root);
        for name in path {
            let mut found = None;
            self.walk(&bucket, &mut |key, value, nested| {
                if nested && key == name.as_bytes() {
                    found = Some(match order.u64(value, 0)? {
                        0 => Bucket::Inline(value.get(16..).unwrap_or_default().to_vec()),
                        root => Bucket::Page(root),
                    });
                }
                Ok(())
            })?;
            let Some(next) = found else { return Ok(None) };
            bucket = next;
        }
        Ok(Some(bucket))
    }

    /// Visit the plain entries of a bucket. A missing bucket is empty.
    pub fn each(
        &mut self,
        path: &[&str],
        mut visit: impl FnMut(&[u8], &[u8]) -> Result<()>,
    ) -> Result<()> {
        let Some(bucket) = self.bucket(path)? else {
            return Ok(());
        };
        self.walk(&bucket, &mut |key, value, nested| {
            if nested {
                return Ok(());
            }
            visit(key, value)
        })
    }
}

fn leaf(order: Order, page: &[u8], visit: Visit<'_>) -> Result<()> {
    for i in 0..usize::from(order.u16(page, 10)?) {
        let at = HEADER + i * ELEMENT;
        let flags = order.u32(page, at)?;
        let [pos, key, value] = [4, 8, 12].map(|field| order.u32(page, at + field));
        let entry = page
            .get(at..)
            .and_then(|rest| rest.get(pos.ok()? as usize..))
            .and_then(|rest| rest.split_at_checked(key.ok()? as usize))
            .and_then(|(key, rest)| Some((key, rest.get(..value.ok()? as usize)?)));
        let (key, value) = entry.context("damaged bbolt entry")?;
        visit(key, value, flags & NESTED != 0)?;
    }
    Ok(())
}
