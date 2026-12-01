//! Stop input explicitly before releasing the stream handle.
pub(super) trait StoppableInput {
  type Error;
  fn stop(&self) -> Result<(), Self::Error>;
}

pub(super) struct OwnedInput<T: StoppableInput>(Option<T>);

impl<T: StoppableInput> OwnedInput<T> {
  pub(super) fn new(stream: T) -> Self {
    Self(Some(stream))
  }

  pub(super) fn stream(&self) -> &T {
    self.0.as_ref().expect("input stream has not been released")
  }

  pub(super) fn release(mut self) -> Result<(), T::Error> {
    self.stop_and_drop()
  }

  fn stop_and_drop(&mut self) -> Result<(), T::Error> {
    match self.0.take() {
      Some(stream) => stream.stop(),
      None => Ok(()),
    }
  }
}

impl<T: StoppableInput> Drop for OwnedInput<T> {
  fn drop(&mut self) {
    let _ = self.stop_and_drop();
  }
}

#[cfg(test)]
mod tests {
  use super::{OwnedInput, StoppableInput};
  use std::cell::{Cell, RefCell};
  use std::rc::Rc;

  struct Input {
    active: Rc<Cell<bool>>,
    events: Rc<RefCell<Vec<&'static str>>>,
    fail_stop: bool,
  }

  impl StoppableInput for Input {
    type Error = &'static str;
    fn stop(&self) -> Result<(), Self::Error> {
      self.events.borrow_mut().push("stop");
      if self.fail_stop {
        return Err("device disappeared");
      }
      self.active.set(false);
      Ok(())
    }
  }

  impl Drop for Input {
    fn drop(&mut self) {
      self.events.borrow_mut().push("drop");
    }
  }

  fn input(fail_stop: bool) -> (OwnedInput<Input>, Rc<Cell<bool>>, Rc<RefCell<Vec<&'static str>>>) {
    let active = Rc::new(Cell::new(true));
    let events = Rc::new(RefCell::new(Vec::new()));
    let stream = OwnedInput::new(Input {
      active: active.clone(),
      events: events.clone(),
      fail_stop,
    });
    (stream, active, events)
  }

  #[test]
  fn release_stops_before_drop_even_when_backend_remains_referenced() {
    let (input, active, events) = input(false);
    assert!(input.stream().active.get());
    assert_eq!(input.release(), Ok(()));
    assert!(!active.get());
    assert_eq!(*events.borrow(), ["stop", "drop"]);
  }

  #[test]
  fn early_exit_still_stops_input_and_releases_handle() {
    let (input, active, events) = input(false);
    drop(input);
    assert!(!active.get());
    assert_eq!(*events.borrow(), ["stop", "drop"]);
  }

  #[test]
  fn failed_stop_releases_handle_and_surfaces_error_once() {
    let (input, _, events) = input(true);
    assert_eq!(input.release(), Err("device disappeared"));
    assert_eq!(*events.borrow(), ["stop", "drop"]);
  }
}
