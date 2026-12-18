#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rectangle {
  pub x: i32,
  pub y: i32,
  pub width: i32,
  pub height: i32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PreviewLayout {
  pub bounds: Rectangle,
  pub opens_left: bool,
  pub pill_top: i32,
}

/// Values are physical display pixels. Leave the floating pill in exactly
/// the same place when adding the transcript panel, even on another display.
pub fn recording_preview_layout(
  pill: Rectangle,
  screen: Rectangle,
  panel_width: i32,
  panel_height: i32,
) -> Option<PreviewLayout> {
  let right = screen.x + screen.width;
  let bottom = screen.y + screen.height;
  if panel_width <= 0
    || panel_height <= 0
    || pill.x < screen.x
    || pill.y < screen.y
    || pill.x + pill.width > right
    || pill.y + pill.height > bottom
  {
    return None;
  }
  let opens_left = if pill.x - screen.x >= panel_width {
    true
  } else if right - (pill.x + pill.width) >= panel_width {
    false
  } else {
    return None;
  };
  let height = panel_height.max(pill.height).min(screen.height);
  let y = (pill.y - (height - pill.height) / 2).clamp(screen.y, bottom - height);
  Some(PreviewLayout {
    bounds: Rectangle {
      x: if opens_left { pill.x - panel_width } else { pill.x },
      y,
      width: pill.width + panel_width,
      height,
    },
    opens_left,
    pill_top: pill.y - y,
  })
}

#[cfg(test)]
mod tests {
  use super::*;

  const SCREEN: Rectangle = Rectangle { x: 0, y: 0, width: 1280, height: 800 };
  #[test]
  fn opens_left_of_default_right_hand_pill_without_moving_it() {
    let pill = Rectangle { x: 1192, y: 327, width: 64, height: 146 };
    let layout = recording_preview_layout(pill, SCREEN, 300, 305).unwrap();
    assert!(layout.opens_left);
    assert_eq!(layout.bounds.x + 300, pill.x);
    assert_eq!(layout.bounds.y + layout.pill_top, pill.y);
    assert_eq!(layout.bounds.width, 364);
  }

  #[test]
  fn opens_right_on_a_negative_origin_display_and_clamps_at_the_top() {
    let secondary = Rectangle { x: -1280, y: -500, ..SCREEN };
    let pill = Rectangle { x: -1250, y: -494, width: 64, height: 146 };
    let layout = recording_preview_layout(pill, secondary, 300, 305).unwrap();
    assert!(!layout.opens_left);
    assert_eq!(layout.bounds.x, pill.x);
    assert_eq!(layout.bounds.y, secondary.y);
    assert_eq!(layout.pill_top, 6);
  }

  #[test]
  fn fits_the_bottom_and_does_not_expand_for_an_offscreen_or_too_narrow_window() {
    let pill = Rectangle { x: 1192, y: 640, width: 64, height: 146 };
    let layout = recording_preview_layout(pill, SCREEN, 300, 305).unwrap();
    assert_eq!(layout.bounds.y + layout.bounds.height, 800);
    assert_eq!(layout.bounds.y + layout.pill_top, pill.y);
    assert!(recording_preview_layout(Rectangle { x: 1300, ..pill }, SCREEN, 300, 305).is_none());
    let narrow = Rectangle { width: 400, ..SCREEN };
    assert!(recording_preview_layout(Rectangle { x: 170, ..pill }, narrow, 300, 305).is_none());
  }
}
