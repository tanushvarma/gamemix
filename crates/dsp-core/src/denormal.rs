/// Replace a subnormal value with `0.0`; all other values (including `NaN`/`inf`) pass through.
///
/// `dsp-core` forbids `unsafe`, so FTZ/DAZ CPU flags are left to the realtime host thread;
/// this software flush is the portable guarantee.
#[inline(always)]
pub fn flush_denormal(x: f32) -> f32 {
    if x != 0.0 && x.abs() < f32::MIN_POSITIVE {
        0.0
    } else {
        x
    }
}

/// Flush every subnormal sample in `buf` to `0.0`, in place.
#[inline]
pub fn flush_denormals(buf: &mut [f32]) {
    for x in buf {
        *x = flush_denormal(*x);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flushes_only_subnormals() {
        let sub = f32::MIN_POSITIVE / 4.0;
        assert!(sub.is_subnormal());
        assert_eq!(flush_denormal(sub), 0.0);
        assert_eq!(flush_denormal(-sub), 0.0);
        assert_eq!(flush_denormal(f32::MIN_POSITIVE), f32::MIN_POSITIVE);
        assert_eq!(flush_denormal(0.5), 0.5);
        assert_eq!(flush_denormal(-0.0).to_bits(), (-0.0f32).to_bits());
    }
}
