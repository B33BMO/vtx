//! Paste buffers, as in tmux: a stack of named text buffers, newest first.
//! Copy-mode yanks and `set-buffer` without `-b` create automatically named
//! buffers (`buffer0`, `buffer1`, ...), which are capped at
//! [`AUTO_LIMIT`]; explicitly named buffers are never dropped automatically.

/// Most automatic buffers kept (tmux's default buffer-limit).
pub const AUTO_LIMIT: usize = 50;

#[derive(Debug, Clone)]
pub struct Buffer {
    pub name: String,
    pub data: String,
    automatic: bool,
}

#[derive(Debug, Default)]
pub struct PasteBuffers {
    /// Newest first.
    items: Vec<Buffer>,
    next_auto: u32,
}

impl PasteBuffers {
    /// Store `data`. With a `name`, replace (or with `append`, extend) that
    /// buffer; without, append to the newest buffer or create a new
    /// automatic one. The buffer moves to the top. Returns its name.
    pub fn set(&mut self, name: Option<&str>, data: &str, append: bool) -> String {
        let existing = match name {
            Some(n) => self.items.iter().position(|b| b.name == n),
            None if append => (!self.items.is_empty()).then_some(0),
            None => None,
        };
        let buf = match existing {
            Some(i) => {
                let mut b = self.items.remove(i);
                if append {
                    b.data.push_str(data);
                } else {
                    b.data = data.to_string();
                }
                b
            }
            None => {
                let (name, automatic) = match name {
                    Some(n) => (n.to_string(), false),
                    None => {
                        let n = format!("buffer{}", self.next_auto);
                        self.next_auto += 1;
                        (n, true)
                    }
                };
                Buffer { name, data: data.to_string(), automatic }
            }
        };
        let name = buf.name.clone();
        self.items.insert(0, buf);
        // Drop the oldest automatic buffers past the limit.
        let mut autos = 0;
        self.items.retain(|b| {
            if b.automatic {
                autos += 1;
                autos <= AUTO_LIMIT
            } else {
                true
            }
        });
        name
    }

    /// The named buffer, or the newest one.
    pub fn get(&self, name: Option<&str>) -> Option<&Buffer> {
        match name {
            Some(n) => self.items.iter().find(|b| b.name == n),
            None => self.items.first(),
        }
    }

    /// Remove the named buffer, or the newest one.
    pub fn delete(&mut self, name: Option<&str>) -> Option<Buffer> {
        let i = match name {
            Some(n) => self.items.iter().position(|b| b.name == n)?,
            None if self.items.is_empty() => return None,
            None => 0,
        };
        Some(self.items.remove(i))
    }

    pub fn rename(&mut self, from: Option<&str>, to: &str) -> Result<(), String> {
        if self.items.iter().any(|b| b.name == to) {
            return Err(format!("buffer {to} already exists"));
        }
        let b = match from {
            Some(n) => self.items.iter_mut().find(|b| b.name == n),
            None => self.items.first_mut(),
        }
        .ok_or("no buffer")?;
        b.name = to.to_string();
        b.automatic = false;
        Ok(())
    }

    pub fn iter(&self) -> impl Iterator<Item = &Buffer> {
        self.items.iter()
    }
}

/// One-line preview of buffer contents for listings.
pub fn preview(data: &str, max: usize) -> String {
    let mut out: String = data
        .chars()
        .map(|c| match c {
            '\n' => '⏎',
            '\t' => ' ',
            c if c.is_control() => '?',
            c => c,
        })
        .take(max)
        .collect();
    if data.chars().count() > max {
        out.push('…');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn automatic_buffers_stack_newest_first() {
        let mut b = PasteBuffers::default();
        assert_eq!(b.set(None, "one", false), "buffer0");
        assert_eq!(b.set(None, "two", false), "buffer1");
        assert_eq!(b.get(None).unwrap().data, "two");
        assert_eq!(b.get(Some("buffer0")).unwrap().data, "one");
        b.set(None, "+more", true);
        assert_eq!(b.get(None).unwrap().data, "two+more");
        assert_eq!(b.delete(None).unwrap().name, "buffer1");
        assert_eq!(b.get(None).unwrap().data, "one");
    }

    #[test]
    fn named_buffers_replace_and_survive_the_limit() {
        let mut b = PasteBuffers::default();
        b.set(Some("keep"), "x", false);
        b.set(Some("keep"), "y", false);
        assert_eq!(b.iter().count(), 1);
        for i in 0..AUTO_LIMIT + 5 {
            b.set(None, &i.to_string(), false);
        }
        assert_eq!(b.iter().filter(|x| x.automatic).count(), AUTO_LIMIT);
        assert_eq!(b.get(Some("keep")).unwrap().data, "y");
        assert!(b.get(Some("buffer0")).is_none(), "oldest automatic buffer dropped");
    }

    #[test]
    fn rename_and_preview() {
        let mut b = PasteBuffers::default();
        b.set(None, "data", false);
        b.rename(None, "mine").unwrap();
        b.set(Some("other"), "", false);
        assert!(b.rename(Some("other"), "mine").is_err());
        assert_eq!(preview("a\nb\tc", 10), "a⏎b c");
        assert_eq!(preview("abcdef", 3), "abc…");
    }
}
