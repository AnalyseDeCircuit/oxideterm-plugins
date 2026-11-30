// Copyright (C) 2026 AnalyseDeCircuit
// SPDX-License-Identifier: GPL-3.0-only

use std::{
    io::{self, Read},
    mem::size_of,
    ptr,
};
use windows_sys::Win32::Graphics::Printing::*;

struct Queue(PRINTER_HANDLE);
impl Drop for Queue {
    fn drop(&mut self) {
        // OpenPrinterW returned this owned handle; a spool job never outlives the queue.
        unsafe {
            ClosePrinter(self.0);
        }
    }
}
fn default_queue() -> io::Result<(Queue, String)> {
    let mut chars = 0;
    // Winspool reports the allocation including its UTF-16 terminator.
    unsafe {
        GetDefaultPrinterW(ptr::null_mut(), &mut chars);
    }
    if chars == 0 || chars > 32768 {
        return Err(io::Error::last_os_error());
    }
    let mut name = vec![0; chars as usize];
    if unsafe { GetDefaultPrinterW(name.as_mut_ptr(), &mut chars) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let end = name
        .iter()
        .position(|n| *n == 0)
        .ok_or(io::ErrorKind::InvalidData)?;
    let text = String::from_utf16(&name[..end]).map_err(|_| io::ErrorKind::InvalidData)?;
    let mut handle = PRINTER_HANDLE::default();
    // No server-supplied string is used to select or open a queue.
    if unsafe { OpenPrinterW(name.as_ptr(), &mut handle, ptr::null()) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((Queue(handle), text))
}
impl Queue {
    fn driver(&self) -> io::Result<String> {
        let mut needed = 0;
        unsafe {
            GetPrinterDriverW(self.0, ptr::null(), 1, ptr::null_mut(), 0, &mut needed);
        }
        if (needed as usize) < size_of::<DRIVER_INFO_1W>() || needed > 1024 * 1024 {
            return Err(io::Error::last_os_error());
        }
        // DRIVER_INFO_1W needs pointer alignment; the name lives inside the same output buffer.
        let mut buf = vec![0usize; (needed as usize).div_ceil(size_of::<usize>())];
        let ptr = buf.as_mut_ptr().cast::<u8>();
        let len = needed;
        if unsafe { GetPrinterDriverW(self.0, ptr::null(), 1, ptr, len, &mut needed) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let name = unsafe { (*ptr.cast::<DRIVER_INFO_1W>()).pName };
        let base = ptr as usize;
        let start = name as usize;
        let end = base + len as usize;
        if start < base + size_of::<DRIVER_INFO_1W>() || start >= end || start % 2 != 0 {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let words = unsafe { std::slice::from_raw_parts(name, (end - start) / 2) };
        let count = words
            .iter()
            .position(|w| *w == 0)
            .ok_or(io::ErrorKind::InvalidData)?;
        String::from_utf16(&words[..count]).map_err(|_| io::ErrorKind::InvalidData.into())
    }
}
pub(super) fn default_printer() -> io::Result<(String, String)> {
    let (queue, name) = default_queue()?;
    Ok((name, queue.driver()?))
}
pub(crate) fn submit(expected_name: &str, expected_driver: &str) -> io::Result<()> {
    let (queue, name) = default_queue()?;
    if name != expected_name || queue.driver()? != expected_driver {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut title: Vec<_> = "OxideTerm\0".encode_utf16().collect();
    let mut datatype: Vec<_> = "RAW\0".encode_utf16().collect();
    let doc = DOC_INFO_1W {
        pDocName: title.as_mut_ptr(),
        pOutputFile: ptr::null_mut(),
        pDatatype: datatype.as_mut_ptr(),
    };
    // The server renders the document using the driver announced at connection time.
    if unsafe { StartDocPrinterW(queue.0, 1, &doc) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let result = (|| {
        let mut buf = [0u8; 32768];
        let mut input = io::stdin().lock();
        loop {
            let n = input.read(&mut buf)?;
            if n == 0 {
                break;
            }
            let mut offset = 0;
            while offset < n {
                let mut written = 0;
                if unsafe {
                    WritePrinter(
                        queue.0,
                        buf[offset..].as_ptr().cast(),
                        (n - offset) as u32,
                        &mut written,
                    )
                } == 0
                {
                    return Err(io::Error::last_os_error());
                }
                if written == 0 || written as usize > n - offset {
                    return Err(io::ErrorKind::WriteZero.into());
                }
                offset += written as usize;
            }
        }
        if unsafe { EndDocPrinter(queue.0) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    })();
    if result.is_err() {
        unsafe {
            AbortPrinter(queue.0);
        }
    }
    result
}
