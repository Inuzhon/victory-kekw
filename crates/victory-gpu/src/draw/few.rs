use super::*;

impl<T: Copy, const N: usize> Few<T, N> {
pub(super) fn push(&mut self, what: T) {
    if self.many.is_empty() && self.len < N {
        self.few[self.len] = what;
        self.len += 1;
    } else {
        if self.many.is_empty() {
            self.many.extend_from_slice(&self.few);
        }
        self.many.push(what);
    }
}

pub(super) fn dedup(&mut self)
where
    T: PartialEq,
{
    if self.many.is_empty() {
        if self.len <= 1 {
            return;
        }
        let mut write = 1;
        for read in 1..self.len {
            if self.few[read] != self.few[write - 1] {
                self.few[write] = self.few[read];
                write += 1;
            }
        }
        self.len = write;
    } else {
        self.many.dedup();
        if self.many.len() <= N {
            let n = self.many.len();
            self.few[..n].copy_from_slice(&self.many);
            self.len = n;
            self.many.clear();
        }
    }
}
}
