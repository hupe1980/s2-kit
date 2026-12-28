use core::fmt;

/// Where in a message a value is, displayed as a JSON pointer.
///
/// It borrows its parents, so walking a message allocates nothing and only a path that
/// is reported is ever written out.
///
/// ```
/// use s2_kit::validate::Path;
///
/// let elements = Path::Root.child("elements");
/// assert_eq!(elements.index(3).child("duration").to_string(), "/elements/3/duration");
/// ```
#[derive(Debug, Clone, Copy)]
pub enum Path<'a> {
    /// The message itself, `""`.
    Root,
    /// A property of an object.
    Child(&'a Path<'a>, &'a str),
    /// An element of an array.
    Index(&'a Path<'a>, usize),
}

impl<'a> Path<'a> {
    /// The property `name` of the object here.
    #[must_use]
    pub const fn child(&'a self, name: &'a str) -> Path<'a> {
        Path::Child(self, name)
    }

    /// The element `index` of the array here.
    #[must_use]
    pub const fn index(&'a self, index: usize) -> Path<'a> {
        Path::Index(self, index)
    }
}

impl fmt::Display for Path<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Path::Root => Ok(()),
            Path::Index(parent, index) => write!(f, "{parent}/{index}"),
            Path::Child(parent, name) => {
                write!(f, "{parent}/")?;
                // RFC 6901: `~` and `/` are the two characters a pointer must escape.
                for part in name.split_inclusive(['~', '/']) {
                    if let Some(rest) = part.strip_suffix('~') {
                        write!(f, "{rest}~0")?;
                    } else if let Some(rest) = part.strip_suffix('/') {
                        write!(f, "{rest}~1")?;
                    } else {
                        f.write_str(part)?;
                    }
                }
                Ok(())
            }
        }
    }
}
