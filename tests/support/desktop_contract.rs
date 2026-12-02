//! The same desktop contracts run on Xvfb and the isolated Wayland fixture.
use autopilot::{
    bitmap::{Bitmap, capture_screen, capture_screen_portion},
    geometry::{Point, Rect, Size},
    mouse, screen,
};
use image::GenericImageView;
use rand::{RngExt, rng};

pub(crate) fn move_to() {
    let size = screen::size();
    let scale = screen::scale();
    let mut rng = rng();
    for _ in 0..100 {
        let x: f64 = rng.random_range(0.0..size.width - 1.0);
        let y: f64 = rng.random_range(0.0..size.height - 1.0);
        let target = round_pt_nearest_hundredth(Point::new(x, y));
        mouse::move_to(target).expect("mouse::move_to call failed");
        std::thread::sleep(std::time::Duration::from_millis(10));
        let result = mouse::location();
        assert_eq!(
            target.scaled(scale).round(),
            result.scaled(scale).round(),
            "{} does not map to same pixel as {} for scale {} at size {}",
            target,
            result,
            scale,
            size
        );
    }

    assert!(matches!(
        mouse::move_to(Point::new(size.width, 0.0)),
        Err(mouse::MouseError::OutOfBounds)
    ));
}

fn round_nearest_hundredth(x: f64) -> f64 {
    (x * 100.0).round() / 100.0
}

fn round_pt_nearest_hundredth(pt: Point) -> Point {
    Point::new(round_nearest_hundredth(pt.x), round_nearest_hundredth(pt.y))
}

pub(crate) fn capture() {
    let mut uncropped: Bitmap = capture_screen().unwrap();
    let size_pixels = screen::size().scaled(screen::scale()).round();
    assert_eq!(uncropped.image.width(), size_pixels.width as u32);
    assert_eq!(uncropped.image.height(), size_pixels.height as u32);
    for offset in [100.0, 100.25, 100.75] {
        let rect = Rect::new(Point::new(offset, offset), Size::new(offset, offset));
        let portion: Bitmap = capture_screen_portion(rect).unwrap();
        let cropped: Bitmap = uncropped.cropped(rect).unwrap();
        assert_eq!(portion.image.dimensions(), cropped.image.dimensions());
        assert_eq!(portion.image, cropped.image);
    }

    // After rounding, the bottom-right capture should match the corresponding
    // crop of the full screenshot.
    let size = screen::size();
    let rect = Rect::new(
        Point::new(size.width - 1.0, size.height - 1.0),
        Size::new(1.0, 1.0),
    );
    let portion = capture_screen_portion(rect).unwrap();
    let size_pixels = rect.scaled(screen::scale()).round();
    let cropped = uncropped.image.crop_imm(
        size_pixels.origin.x as u32,
        size_pixels.origin.y as u32,
        size_pixels.size.width as u32,
        size_pixels.size.height as u32,
    );
    assert_eq!(portion.image, cropped);

    let outside = Rect::new(rect.origin, Size::new(2.0, 2.0));
    assert!(matches!(
        capture_screen_portion(outside),
        Err(image::ImageError::Limits(_))
    ));
}
