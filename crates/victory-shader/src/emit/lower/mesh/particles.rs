use super::super::*;

impl<'a> Lower<'a> {
/// Measure the primitive before the title's divergent discard paths. The
/// Jacobian of two barycentric coordinates estimates the reciprocal area
/// of the billboard in screen pixels (exact for a camera-facing quad).
pub(crate) fn particle_footprint(&mut self) -> Result<V, Why> {
    let Val::I32(i) = self.barycentric(Barycentric::PerspectiveCenter, 0) else { return Err("particle barycentric i"); };
    let Val::I32(j) = self.barycentric(Barycentric::PerspectiveCenter, 1) else { return Err("particle barycentric j"); };
    let (i, j) = (self.as_float(i), self.as_float(j));
    let (ix, iy) = (self.unary(83, i), self.unary(84, i));
    let (jx, jy) = (self.unary(83, j), self.unary(84, j));
    let c = self.cur;
    let a = self.s.m.bin(c, Bin::Mul, ix, jy);
    let b = self.s.m.bin(c, Bin::Mul, iy, jx);
    let det = self.s.m.bin(c, Bin::Sub, a, b);
    let inv_area = self.unary(6, det);
    // Full weight below 16 pixels, fading to zero by 64 pixels.
    let wide = self.s.m.f32((1.0_f32 / 64.0).to_bits());
    let ramp = self.s.m.f32((64.0_f32 / 3.0).to_bits());
    let distance = self.s.m.bin(c, Bin::Sub, inv_area, wide);
    let weight = self.s.m.bin(c, Bin::Mul, distance, ramp);
    Ok(self.unary(7, weight))
}

/// Compute one hue-preserving scale from the bright tail of the source.
pub(crate) fn particle_light_scale(&mut self, rgb: [Value; 3], knee: f32, weight: V) -> Result<V, Why> {
    let (r, g, b) = (self.float_of(rgb[0])?, self.float_of(rgb[1])?, self.float_of(rgb[2])?);
    let rg = self.binary(35, r, g);
    let peak = self.binary(35, rg, b);
    let c = self.cur;
    let one = self.s.m.f32(1.0_f32.to_bits());
    let knee = self.s.m.f32(knee.to_bits());
    let safe_peak = self.binary(35, peak, knee);
    // For peak > knee the curve is 2*knee - knee*knee/peak, with
    // value and slope continuous at knee. A dim particle has scale 1.
    let ratio = self.s.m.bin(c, Bin::SDiv, knee, safe_peak);
    let lost = self.s.m.bin(c, Bin::Sub, one, ratio);
    let lost_squared = self.s.m.bin(c, Bin::Mul, lost, lost);
    let loss = self.s.m.bin(c, Bin::Mul, weight, lost_squared);
    Ok(self.s.m.bin(c, Bin::Sub, one, loss))
}
}
