use crate::term::Winsize;

/// What came of a [`Process::io`].
pub enum Io {
  Read(std::io::Result<usize>),
  Written(std::io::Result<usize>),
}

pub trait Process {
  fn on_exited(&mut self);

  fn pid(&self) -> u32;

  /// Reads the process's output into `output`, if that is given, or writes
  /// some of `input`, if there is any: whichever it is ready for first.
  /// Neither waits for the other, as a process may take no input until its
  /// output is read. Dropped before it is done, it did nothing.
  async fn io(&mut self, output: Option<&mut [u8]>, input: &[u8]) -> Io;

  #[cfg(test)]
  async fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
    match self.io(Some(buf), &[]).await {
      Io::Read(read) => read,
      Io::Written(_) => unreachable!("there is no input"),
    }
  }

  fn send_signal(&mut self, sig: i32, group: bool) -> std::io::Result<()>;

  async fn kill(&mut self, group: bool) -> std::io::Result<()>;

  fn resize(&mut self, size: Winsize) -> std::io::Result<()>;
}
