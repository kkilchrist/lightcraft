// The light film halation spreads (`lightcraft_pipeline::halation::spread`; keep in step with it), reduced while it
// is computed, so no full-size copy is made. Bindings: a, table (`resize` taps, u32), c, dst.

// Layer exposures of `a`'s pixel `i` (`Look::exposure`). P[4] = gain, P[5..14] = matrix by rows.
fn film_exposure(i: u32) -> vec3<f32> {
    let v = max(vec3<f32>(a[3u * i], a[3u * i + 1u], a[3u * i + 2u]) * pf(4u), vec3<f32>(0.0));
    return max(vec3<f32>(
        pf(5u) * v.x + pf(6u) * v.y + pf(7u) * v.z,
        pf(8u) * v.x + pf(9u) * v.y + pf(10u) * v.z,
        pf(11u) * v.x + pf(12u) * v.y + pf(13u) * v.z,
    ), vec3<f32>(0.0));
}

// `Halation::bright`. P[14] = boost.
fn film_bright(e: vec3<f32>) -> f32 {
    let mx = max(e.x, max(e.y, e.z));
    if (pf(14u) == 0.0 || mx <= exp2(BOOST_FROM)) {
        return 0.0;
    }
    return sstep(BOOST_FROM, BOOST_FULL, log2(mx));
}

// `resize_h` of the bright mask. P: sw, h, dw, dh.
@compute @workgroup_size(16, 16)
fn film_bright_h(@builtin(global_invocation_id) g: vec3<u32>) {
    if (g.x >= pu(2u) || g.y >= pu(1u)) {
        return;
    }
    let lo = table[3u * g.x];
    let off = table[3u * g.x + 2u];
    var acc = 0.0;
    for (var k = 0u; k < table[3u * g.x + 1u]; k++) {
        acc += film_bright(film_exposure(g.y * pu(0u) + lo + k)) * bitcast<f32>(table[off + k]);
    }
    dst[g.y * pu(2u) + g.x] = acc;
}

// `resize_h` of `Halation::source`; c: the blurred, reduced bright mask (dw × dh).
@compute @workgroup_size(16, 16)
fn film_source_h(@builtin(global_invocation_id) g: vec3<u32>) {
    let sw = pu(0u);
    let h = pu(1u);
    let dw = pu(2u);
    let dh = pu(3u);
    if (g.x >= dw || g.y >= h) {
        return;
    }
    let row = min(g.y * dh / h, dh - 1u) * dw;
    let lo = table[3u * g.x];
    let off = table[3u * g.x + 2u];
    var acc = vec3<f32>(0.0);
    for (var k = 0u; k < table[3u * g.x + 1u]; k++) {
        let x = lo + k;
        var e = film_exposure(g.y * sw + x);
        let t = film_bright(e);
        if (t > 0.0) {
            e = e * exp2(pf(14u) * t * (1.0 - sstep(CROWD_FROM, CROWD_FULL, c[row + min(x * dw / sw, dw - 1u)])));
        }
        acc += e * bitcast<f32>(table[off + k]);
    }
    let o = 3u * (g.y * dw + g.x);
    dst[o] = acc.x;
    dst[o + 1u] = acc.y;
    dst[o + 2u] = acc.z;
}

// dst = a · P[1] + c (the running sum) · P[2]. P[0] = value count.
@compute @workgroup_size(256)
fn film_add(@builtin(global_invocation_id) g: vec3<u32>, @builtin(num_workgroups) nw: vec3<u32>) {
    let i = lin_index(g, nw);
    if (i >= pu(0u)) {
        return;
    }
    var v = a[i] * pf(1u);
    if (pf(2u) != 0.0) {
        v += c[i] * pf(2u);
    }
    dst[i] = v;
}
