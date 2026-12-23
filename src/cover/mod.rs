mod codec;

use anyhow::{Result, ensure};

const W: usize = 748;
const H: usize = 440;
const CARD_W: f64 = 267.;
const CARD_H: f64 = 400.;

type Pixel = [u8; 3];

struct Image {
    w: usize,
    h: usize,
    pixels: Vec<Pixel>,
}

impl Image {
    fn new(w: usize, h: usize) -> Self {
        Self {
            w,
            h,
            pixels: vec![[0; 3]; w * h],
        }
    }

    fn sample(&self, x: f64, y: f64) -> Pixel {
        let x = x.clamp(0., (self.w - 1) as f64);
        let y = y.clamp(0., (self.h - 1) as f64);
        let (left, top) = (x as usize, y as usize);
        let (right, bottom) = ((left + 1).min(self.w - 1), (top + 1).min(self.h - 1));
        let mix = |a: u8, b: u8, t: f64| a as f64 * (1. - t) + b as f64 * t;
        std::array::from_fn(|i| {
            let row = |j: usize| {
                mix(
                    self.pixels[j * self.w + left][i],
                    self.pixels[j * self.w + right][i],
                    x.fract(),
                )
            };
            (row(top) * (1. - y.fract()) + row(bottom) * y.fract()).round() as u8
        })
    }

    /// The final Gaussian blur of NUMParser, with sigma 0.5 and radius 2.
    fn soften(&mut self) {
        let weights: [f64; 3] = std::array::from_fn(|d| (-2. * (d * d) as f64).exp());
        for (rows, cols, stride, step) in [(self.h, self.w, self.w, 1), (self.w, self.h, 1, self.w)]
        {
            let source = self.pixels.clone();
            for i in 0..rows {
                for j in 0..cols {
                    let mut sum = [0.; 3];
                    let mut total = 0.;
                    for k in j.saturating_sub(2)..=(j + 2).min(cols - 1) {
                        let weight = weights[j.abs_diff(k)];
                        total += weight;
                        for (out, value) in sum.iter_mut().zip(source[i * stride + k * step]) {
                            *out += weight * value as f64;
                        }
                    }
                    self.pixels[i * stride + j * step] = sum.map(|v| (v / total).round() as u8);
                }
            }
        }
    }

    fn blur(&mut self, radius: usize) {
        let mut buffer = vec![[0; 3]; self.pixels.len()];
        for (rows, cols, stride, step) in [(self.h, self.w, self.w, 1), (self.w, self.h, 1, self.w)]
        {
            for i in 0..rows {
                let index = |j: usize| i * stride + j * step;
                let mut sum = [0i32; 3];
                for j in 0..cols {
                    let start = j.saturating_sub(radius);
                    let end = (j + radius).min(cols - 1);
                    for (c, total) in sum.iter_mut().enumerate() {
                        if j == 0 {
                            *total = (0..=end).map(|x| self.pixels[index(x)][c] as i32).sum();
                        } else {
                            if j + radius < cols {
                                *total += self.pixels[index(end)][c] as i32;
                            }
                            if j > radius {
                                *total -= self.pixels[index(start - 1)][c] as i32;
                            }
                        }
                        buffer[index(j)][c] = (*total / (end - start + 1) as i32) as u8;
                    }
                }
            }
            std::mem::swap(&mut self.pixels, &mut buffer);
        }
    }

    fn background(&mut self, image: Option<Image>) {
        if let Some(bg) = image {
            let scale = (W as f64 / bg.w as f64).max(H as f64 / bg.h as f64);
            for (i, p) in self.pixels.iter_mut().enumerate() {
                let x = ((i % W) as f64 - W as f64 / 2.) / scale + bg.w as f64 / 2.;
                let y = ((i / W) as f64 - H as f64 / 2.) / scale + bg.h as f64 / 2.;
                *p = bg.sample(x, y).map(|v| v.saturating_sub(127));
            }
            for _ in 0..3 {
                self.blur(5);
            }
        } else {
            for (i, p) in self.pixels.iter_mut().enumerate() {
                let x = i % W;
                let y = i / W;
                *p = [(38 + 26 * (x * W + y * H) / (W * W + H * H)) as u8; 3];
            }
        }
    }

    fn draw_card(&mut self, image: Image, layer: usize, count: usize) {
        let (x, y, degrees): (f64, f64, f64) = [
            (-50., 60., 0.),
            (167., 80., 5.),
            (384., 120., 10.),
            (601., 180., 15.),
        ][layer];
        let (sin, cos) = degrees.to_radians().sin_cos();
        let scale = (CARD_W / image.w as f64).min(CARD_H / image.h as f64);
        let brightness = 1. - 0.9 * layer as f64 / count as f64;
        for i in 0..self.pixels.len() {
            let dx = (i % W) as f64 - (x + CARD_W / 2.);
            let dy = (i / W) as f64 - (y + CARD_H / 2.);
            let (u, v) = (cos * dx + sin * dy, -sin * dx + cos * dy);
            let a = (u.abs() - CARD_W / 2. + 20.).max(0.);
            let b = (v.abs() - CARD_H / 2. + 20.).max(0.);
            if a * a + b * b > 400. {
                continue;
            }
            let px = u / scale + image.w as f64 / 2.;
            let py = v / scale + image.h as f64 / 2.;
            if px >= 0. && py >= 0. && px < image.w as f64 && py < image.h as f64 {
                self.pixels[i] = image.sample(px, py).map(|v| (brightness * v as f64) as u8);
            }
        }
    }
}

/// Compose one to four ranked posters, keeping the first poster in front.
pub fn render(posters: Vec<Vec<u8>>, backdrop: Option<Vec<u8>>) -> Result<Vec<u8>> {
    let count = posters.len();
    ensure!((1..=4).contains(&count), "expected one to four posters");
    let mut canvas = Image::new(W, H);
    canvas.background(backdrop.and_then(|buf| Image::decode(buf).ok()));
    for (layer, data) in posters.into_iter().enumerate().rev() {
        canvas.draw_card(Image::decode(data)?, layer, count);
    }
    canvas.soften();
    canvas.png()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn final_blur_keeps_details_and_flat_areas() {
        let mut dot = Image::new(5, 5);
        dot.pixels[12] = [255; 3];
        dot.soften();
        assert_eq!(dot.pixels[12], [158; 3]);
        for neighbor in [7, 11, 13, 17] {
            assert_eq!(dot.pixels[neighbor], [21; 3]);
        }
        let mut flat = Image::new(3, 2);
        flat.pixels.fill([90, 17, 255]);
        flat.soften();
        assert!(flat.pixels.iter().all(|p| *p == [90, 17, 255]));
    }

    #[test]
    fn rejects_invalid_images_without_allocating_the_canvas() {
        assert!(render(vec![], None).is_err());
        assert!(Image::decode(vec![0xff, 0xd8, 0xff]).is_err());
        assert!(
            Image::decode(
                b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\xff\xff\xff\xff\xff\xff\xff\xff".to_vec()
            )
            .is_err()
        );
    }

    #[test]
    fn decodes_jpeg_and_png_and_keeps_the_first_card_visible() -> Result<()> {
        let mut card = Image::new(20, 30);
        card.pixels.fill([230, 0, 0]);
        let red = card.encode(true)?;
        card.pixels.fill([0, 200, 0]);
        let green = card.png()?;
        let image = Image::decode(render(vec![red, green.clone()], Some(green))?)?;
        assert_eq!((image.w, image.h), (748, 440));
        let front = image.pixels[200 * W + 100];
        let back = image.pixels[200 * W + 300];
        assert!(front[0] > 220 && front[1] < 5);
        assert!(back[1] > 80 && back[0] < 5);
        Ok(())
    }
}
