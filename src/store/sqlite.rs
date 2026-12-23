//! Small ownership boundary for the bundled SQLite. All SQL is static and all
//! user data goes through bound parameters. Only text result columns are used.
use anyhow::{Context, Result, anyhow, ensure};
use libsqlite3_sys::*;
use std::{
    ffi::{CStr, CString, c_int},
    path::Path,
    ptr,
};

pub(super) struct Connection(*mut sqlite3);

// SAFETY: the connection owns its handle and is opened in serialized mode.
// The Store mutex also serializes every operation and transaction.
unsafe impl Send for Connection {}

impl Drop for Connection {
    fn drop(&mut self) {
        // SAFETY: statements borrow us and are finalized before the connection.
        unsafe {
            sqlite3_close(self.0);
        }
    }
}

impl Connection {
    pub fn open(path: &Path) -> Result<Self> {
        let filename = CString::new(path.to_str().context("non-UTF8 database path")?)?;
        let mut handle = ptr::null_mut();
        let flags = SQLITE_OPEN_READWRITE | SQLITE_OPEN_CREATE | SQLITE_OPEN_FULLMUTEX;
        // SAFETY: the path is NUL-terminated and handle is a writable out parameter.
        let status = unsafe { sqlite3_open_v2(filename.as_ptr(), &mut handle, flags, ptr::null()) };
        ensure!(!handle.is_null(), "could not allocate SQLite connection");
        let db = Self(handle);
        db.check(status)?;
        // SAFETY: db owns a live handle.
        db.check(unsafe { sqlite3_busy_timeout(db.0, 5000) })?;
        Ok(db)
    }

    fn check(&self, status: c_int) -> Result<()> {
        if status == SQLITE_OK {
            return Ok(());
        }
        // SAFETY: SQLite owns this string until the next call. Copy the error now.
        let msg = unsafe { CStr::from_ptr(sqlite3_errmsg(self.0)) }.to_string_lossy();
        Err(anyhow!("SQLite {status}: {msg}"))
    }

    pub fn prepare(&self, sql: &'static str) -> Result<Statement<'_>> {
        let mut raw = ptr::null_mut();
        // SAFETY: SQL is a valid byte slice of the supplied length; SQLite copies it.
        self.check(unsafe {
            sqlite3_prepare_v2(
                self.0,
                sql.as_ptr().cast(),
                sql.len().try_into()?,
                &mut raw,
                ptr::null_mut(),
            )
        })?;
        ensure!(!raw.is_null(), "empty SQL statement");
        Ok(Statement {
            db: self,
            raw,
            values: Vec::new(),
        })
    }

    pub fn exec(&self, sql: &'static str, values: &[&str]) -> Result<()> {
        self.prepare(sql)?.execute(values)
    }

    pub fn transaction<T>(&self, work: impl FnOnce() -> Result<T>) -> Result<T> {
        self.exec("BEGIN IMMEDIATE", &[])?;
        let result = work().and_then(|out| {
            self.exec("COMMIT", &[])?;
            Ok(out)
        });
        if result.is_err() {
            let _ = self.exec("ROLLBACK", &[]);
        }
        result
    }
}

pub(super) struct Statement<'c> {
    db: &'c Connection,
    raw: *mut sqlite3_stmt,
    // SQLITE_STATIC borrows the string allocations until reset or finalize.
    values: Vec<CString>,
}

impl Drop for Statement<'_> {
    fn drop(&mut self) {
        // SAFETY: unique live statement, with its values and connection still alive.
        unsafe {
            sqlite3_finalize(self.raw);
        }
    }
}

impl Statement<'_> {
    pub fn bind(&mut self, values: &[&str]) -> Result<()> {
        // SAFETY: all calls use our valid statement. Release SQLite's references
        // before dropping the CStrings backing the previous set of parameters.
        unsafe {
            self.db.check(sqlite3_reset(self.raw))?;
            self.db.check(sqlite3_clear_bindings(self.raw))?;
            ensure!(
                sqlite3_bind_parameter_count(self.raw) as usize == values.len(),
                "wrong SQL parameter count"
            );
        }
        self.values.clear();
        for (i, value) in values.iter().enumerate() {
            self.values.push(CString::new(*value)?);
            // SAFETY: each CString owns a stable NUL-terminated allocation.
            self.db.check(unsafe {
                sqlite3_bind_text(
                    self.raw,
                    (i + 1) as c_int,
                    self.values[i].as_ptr(),
                    -1,
                    None,
                )
            })?;
        }
        Ok(())
    }

    pub fn next(&mut self) -> Result<Option<&[u8]>> {
        // SAFETY: exclusive borrow forbids stepping or resetting while column
        // bytes are live. All SELECTs have one non-null text column.
        unsafe {
            match sqlite3_step(self.raw) {
                SQLITE_DONE => Ok(None),
                SQLITE_ROW => {
                    let ptr = sqlite3_column_text(self.raw, 0);
                    ensure!(!ptr.is_null(), "expected text column");
                    let size = sqlite3_column_bytes(self.raw, 0);
                    Ok(Some(std::slice::from_raw_parts(ptr, size.try_into()?)))
                }
                code => {
                    self.db.check(code)?;
                    unreachable!()
                }
            }
        }
    }

    pub fn execute(&mut self, values: &[&str]) -> Result<()> {
        self.bind(values)?;
        while self.next()?.is_some() {}
        Ok(())
    }
}
