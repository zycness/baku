//! Native port of Blender 5.3's io_anim_bvh add-on: import_anim.bvh and export_anim.bvh.
//!
//! The parser, armature construction, keyframe baking and writer are a line-for-line port of
//! import_bvh.py and export_bvh.py. Blender's mathutils maths (Euler orders, matrix inverse,
//! matrix-to-euler compatibility, matrix-to-quaternion) are ported from blenlib's
//! math_rotation_c.cc and math_matrix_c.cc in single precision, as mathutils computes them, so
//! the baked keyframes and the exported motion values match stock's.
//!
//! All RNA access runs on the engine thread, sharing a running script's handle table when there
//! is one (the same guard the glTF/FBX importers use).

pub(super) mod export;
pub(super) mod import;

use serde_json::Value;

/// The shortest path from one axis/up pair to Blender's (+Y forward, +Z up), as
/// `bpy_extras.io_utils.axis_conversion(...)` builds it: a rotation matrix (column-major,
/// matching mathutils' storage) whose columns are the images of the source X, Y and Z axes.
pub(super) fn axis_conversion(forward: &str, up: &str) -> Result<Mat4, String> {
    let (fwd_axis, fwd_sign) = axis_vector(forward)?;
    let (up_axis, up_sign) = axis_vector(up)?;
    if fwd_axis == up_axis {
        return Err("Invalid axis arguments passed, cannot use up/forward on the same axis".into());
    }
    let mut columns = [[0.0f32; 4]; 4];
    let image_fwd = [0.0f32, fwd_sign as f32, 0.0];
    let image_up = [0.0f32, 0.0, up_sign as f32];
    columns[fwd_axis] = [image_fwd[0], image_fwd[1], image_fwd[2], 0.0];
    columns[up_axis] = [image_up[0], image_up[1], image_up[2], 0.0];
    // The remaining axis keeps the frame right-handed: for a cyclic (i, j, k), e_i = e_j x e_k.
    let remaining = 3 - fwd_axis - up_axis;
    let (j, k) = if (remaining + 1) % 3 == fwd_axis {
        (fwd_axis, up_axis)
    } else {
        (up_axis, fwd_axis)
    };
    let (a, b) = (columns[j], columns[k]);
    columns[remaining] = [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
        0.0,
    ];
    columns[3][3] = 1.0;
    Ok(columns)
}

/// An axis name as ('X'|'Y'|'Z' index, sign).
fn axis_vector(name: &str) -> Result<(usize, i32), String> {
    let (sign, letter) = match name.as_bytes() {
        [b'-', letter] => (-1, *letter),
        [letter] => (1, *letter),
        _ => return Err(format!("invalid axis '{name}'")),
    };
    let axis = match letter {
        b'X' => 0,
        b'Y' => 1,
        b'Z' => 2,
        _ => return Err(format!("invalid axis '{name}'")),
    };
    Ok((axis, sign))
}

/// A column-major 3x3 matrix: `m[column][row]`, the layout blenlib and mathutils store.
pub(super) type Mat3 = [[f32; 3]; 3];
/// A column-major 4x4 matrix: `m[column][row]`.
pub(super) type Mat4 = [[f32; 4]; 4];

pub(super) fn mat4_identity() -> Mat4 {
    let mut m = [[0.0f32; 4]; 4];
    for (i, column) in m.iter_mut().enumerate() {
        column[i] = 1.0;
    }
    m
}

/// `mathutils.Matrix(matrix)`: the shim hands matrices column-major, as mathutils stores them.
pub(super) fn mat4_from_array(values: &[f32]) -> Mat4 {
    let mut m = [[0.0f32; 4]; 4];
    for (index, &value) in values.iter().take(16).enumerate() {
        m[index / 4][index % 4] = value;
    }
    m
}

pub(super) fn mat4_to_array(m: &Mat4) -> [f32; 16] {
    let mut out = [0.0f32; 16];
    for (column, values) in m.iter().enumerate() {
        for (row, &value) in values.iter().enumerate() {
            out[column * 4 + row] = value;
        }
    }
    out
}

/// `Matrix.Translation(v)`.
pub(super) fn mat4_translation(v: [f32; 3]) -> Mat4 {
    let mut m = mat4_identity();
    m[3][0] = v[0];
    m[3][1] = v[1];
    m[3][2] = v[2];
    m
}

/// `Matrix.to_translation()`.
pub(super) fn mat4_to_translation(m: &Mat4) -> [f32; 3] {
    [m[3][0], m[3][1], m[3][2]]
}

/// `Matrix.to_3x3()`.
pub(super) fn mat4_to_mat3(m: &Mat4) -> Mat3 {
    let mut out = [[0.0f32; 3]; 3];
    for (column, values) in out.iter_mut().enumerate() {
        values.copy_from_slice(&m[column][..3]);
    }
    out
}

/// `Matrix.to_4x4()` on a 3x3 matrix (`resize_4x4`).
pub(super) fn mat3_to_mat4(m: &Mat3) -> Mat4 {
    let mut out = mat4_identity();
    for (column, values) in m.iter().enumerate() {
        out[column][..3].copy_from_slice(values);
    }
    out
}

/// `matrix @ matrix` for mathutils' matrices: each element is a dot product accumulated in
/// double precision from the float32 entries and rounded back to float32, exactly as
/// `Matrix_matmul` in mathutils_Matrix.cc computes it.
pub(super) fn mat4_mul(a: &Mat4, b: &Mat4) -> Mat4 {
    let mut r = [[0.0f32; 4]; 4];
    for column in 0..4 {
        for row in 0..4 {
            let mut dot = 0.0f64;
            for item in 0..4 {
                // The product is float*float rounded to float, then accumulated in double.
                dot += f64::from(a[item][row] * b[column][item]);
            }
            r[column][row] = dot as f32;
        }
    }
    r
}

/// `determinant_m3_array` / `determinant_m3`.
pub(super) fn mat3_determinant(m: &Mat3) -> f32 {
    m[0][0] * (m[1][1] * m[2][2] - m[1][2] * m[2][1])
        - m[1][0] * (m[0][1] * m[2][2] - m[0][2] * m[2][1])
        + m[2][0] * (m[0][1] * m[1][2] - m[0][2] * m[1][1])
}

/// `adjoint_m3_m3`.
fn mat3_adjoint(m: &Mat3) -> Mat3 {
    let (m00, m01, m02) = (m[0][0], m[0][1], m[0][2]);
    let (m10, m11, m12) = (m[1][0], m[1][1], m[1][2]);
    let (m20, m21, m22) = (m[2][0], m[2][1], m[2][2]);
    [
        [
            m11 * m22 - m12 * m21,
            -m01 * m22 + m02 * m21,
            m01 * m12 - m02 * m11,
        ],
        [
            -m10 * m22 + m12 * m20,
            m00 * m22 - m02 * m20,
            -m00 * m12 + m02 * m10,
        ],
        [
            m10 * m21 - m11 * m20,
            -m00 * m21 + m01 * m20,
            m00 * m11 - m01 * m10,
        ],
    ]
}

/// `mathutils.Matrix.inverted()` for a 3x3: adjoint over determinant, as `Matrix_invert` does.
pub(super) fn mat3_invert(m: &Mat3) -> Option<Mat3> {
    let det = mat3_determinant(m);
    if det == 0.0 {
        return None;
    }
    let mut adjoint = mat3_adjoint(m);
    for column in adjoint.iter_mut() {
        for value in column.iter_mut() {
            *value /= det;
        }
    }
    Some(adjoint)
}

/// `determinant_m4`.
fn mat4_determinant(m: &Mat4) -> f32 {
    let det3 = |a1: f32, a2: f32, a3: f32, b1: f32, b2: f32, b3: f32, c1: f32, c2: f32, c3: f32| {
        a1 * (b2 * c3 - b3 * c2) - b1 * (a2 * c3 - a3 * c2) + c1 * (a2 * b3 - a3 * b2)
    };
    let (a1, b1, c1, d1) = (m[0][0], m[0][1], m[0][2], m[0][3]);
    let (a2, b2, c2, d2) = (m[1][0], m[1][1], m[1][2], m[1][3]);
    let (a3, b3, c3, d3) = (m[2][0], m[2][1], m[2][2], m[2][3]);
    let (a4, b4, c4, d4) = (m[3][0], m[3][1], m[3][2], m[3][3]);
    a1 * det3(b2, b3, b4, c2, c3, c4, d2, d3, d4) - b1 * det3(a2, a3, a4, c2, c3, c4, d2, d3, d4)
        + c1 * det3(a2, a3, a4, b2, b3, b4, d2, d3, d4)
        - d1 * det3(a2, a3, a4, b2, b3, b4, c2, c3, c4)
}

/// `mathutils.Matrix.inverted()` for a 4x4: adjoint over determinant.
pub(super) fn mat4_invert(m: &Mat4) -> Option<Mat4> {
    let det = mat4_determinant(m);
    if det == 0.0 {
        return None;
    }
    let det3 = |a1: f32, a2: f32, a3: f32, b1: f32, b2: f32, b3: f32, c1: f32, c2: f32, c3: f32| {
        a1 * (b2 * c3 - b3 * c2) - b1 * (a2 * c3 - a3 * c2) + c1 * (a2 * b3 - a3 * b2)
    };
    let (a1, b1, c1, d1) = (m[0][0], m[0][1], m[0][2], m[0][3]);
    let (a2, b2, c2, d2) = (m[1][0], m[1][1], m[1][2], m[1][3]);
    let (a3, b3, c3, d3) = (m[2][0], m[2][1], m[2][2], m[2][3]);
    let (a4, b4, c4, d4) = (m[3][0], m[3][1], m[3][2], m[3][3]);
    let mut adj = [[0.0f32; 4]; 4];
    adj[0][0] = det3(b2, b3, b4, c2, c3, c4, d2, d3, d4);
    adj[1][0] = -det3(a2, a3, a4, c2, c3, c4, d2, d3, d4);
    adj[2][0] = det3(a2, a3, a4, b2, b3, b4, d2, d3, d4);
    adj[3][0] = -det3(a2, a3, a4, b2, b3, b4, c2, c3, c4);
    adj[0][1] = -det3(b1, b3, b4, c1, c3, c4, d1, d3, d4);
    adj[1][1] = det3(a1, a3, a4, c1, c3, c4, d1, d3, d4);
    adj[2][1] = -det3(a1, a3, a4, b1, b3, b4, d1, d3, d4);
    adj[3][1] = det3(a1, a3, a4, b1, b3, b4, c1, c3, c4);
    adj[0][2] = det3(b1, b2, b4, c1, c2, c4, d1, d2, d4);
    adj[1][2] = -det3(a1, a2, a4, c1, c2, c4, d1, d2, d4);
    adj[2][2] = det3(a1, a2, a4, b1, b2, b4, d1, d2, d4);
    adj[3][2] = -det3(a1, a2, a4, b1, b2, b4, c1, c2, c4);
    adj[0][3] = -det3(b1, b2, b3, c1, c2, c3, d1, d2, d3);
    adj[1][3] = det3(a1, a2, a3, c1, c2, c3, d1, d2, d3);
    adj[2][3] = -det3(a1, a2, a3, b1, b2, b3, d1, d2, d3);
    adj[3][3] = det3(a1, a2, a3, b1, b2, b3, c1, c2, c3);
    for column in adj.iter_mut() {
        for value in column.iter_mut() {
            *value /= det;
        }
    }
    Some(adj)
}

/// `normalize_m3`: each column scaled to unit length (blenlib normalizes columns).
pub(super) fn mat3_normalize(m: &mut Mat3) {
    for column in m.iter_mut() {
        let squared = column[0] * column[0] + column[1] * column[1] + column[2] * column[2];
        // normalize_v3 multiplies by the reciprocal length, it does not divide.
        let scale = 1.0f32 / squared.sqrt();
        for value in column.iter_mut() {
            *value *= scale;
        }
    }
}

/// An Euler rotation order: the axes in the order the angles are applied, as blenlib's
/// `RotOrderInfo` (axis indices and the permutation parity).
#[derive(Clone, Copy, Debug)]
pub(super) struct EulOrder {
    pub axes: [usize; 3],
    pub parity: bool,
}

impl EulOrder {
    pub(super) fn parse(name: &str) -> Option<Self> {
        let (axes, parity) = match name {
            "XYZ" => ([0, 1, 2], false),
            "XZY" => ([0, 2, 1], true),
            "YXZ" => ([1, 0, 2], true),
            "YZX" => ([1, 2, 0], false),
            "ZXY" => ([2, 0, 1], false),
            "ZYX" => ([2, 1, 0], true),
            _ => return None,
        };
        Some(Self { axes, parity })
    }

    pub(super) fn reversed(self) -> String {
        let letters = ["X", "Y", "Z"];
        let mut out = String::with_capacity(3);
        for axis in self.axes.iter().rev() {
            out.push_str(letters[*axis]);
        }
        out
    }
}

/// `eulO_to_mat3`.
pub(super) fn eul_to_mat3(e: [f32; 3], order: EulOrder) -> Mat3 {
    let [i, j, k] = order.axes;
    let (ti, tj, th) = if order.parity {
        (-e[i], -e[j], -e[k])
    } else {
        (e[i], e[j], e[k])
    };
    let (ti, tj, th) = (ti as f64, tj as f64, th as f64);
    let ci = ti.cos();
    let cj = tj.cos();
    let ch = th.cos();
    let si = ti.sin();
    let sj = tj.sin();
    let sh = th.sin();
    let cc = ci * ch;
    let cs = ci * sh;
    let sc = si * ch;
    let ss = si * sh;
    let mut m = [[0.0f32; 3]; 3];
    m[i][i] = (cj * ch) as f32;
    m[j][i] = (sj * sc - cs) as f32;
    m[k][i] = (sj * cc + ss) as f32;
    m[i][j] = (cj * sh) as f32;
    m[j][j] = (sj * ss + cc) as f32;
    m[k][j] = (sj * cs - sc) as f32;
    m[i][k] = (-sj) as f32;
    m[j][k] = (cj * si) as f32;
    m[k][k] = (cj * ci) as f32;
    m
}

/// `mat3_normalized_to_eulo2`: the two euler solutions for a normalized matrix.
fn mat3_normalized_to_eulo2(m: &Mat3, order: EulOrder) -> ([f32; 3], [f32; 3]) {
    let [i, j, k] = order.axes;
    let cy = m[i][i].hypot(m[i][j]);
    let mut eul1 = [0.0f32; 3];
    let mut eul2 = [0.0f32; 3];
    if cy > f32::EPSILON {
        eul1[i] = m[j][k].atan2(m[k][k]);
        eul1[j] = (-m[i][k]).atan2(cy);
        eul1[k] = m[i][j].atan2(m[i][i]);
        eul2[i] = (-m[j][k]).atan2(-m[k][k]);
        eul2[j] = (-m[i][k]).atan2(-cy);
        eul2[k] = (-m[i][j]).atan2(-m[i][i]);
    } else {
        eul1[i] = (-m[k][j]).atan2(m[j][j]);
        eul1[j] = (-m[i][k]).atan2(cy);
        eul1[k] = 0.0;
        eul2 = eul1;
    }
    if order.parity {
        for v in eul1.iter_mut().chain(eul2.iter_mut()) {
            *v = -*v;
        }
    }
    (eul1, eul2)
}

/// `compatible_eul`: wrap each angle to within 180 degrees of the previous one and flip the
/// decompositions that jump between equivalent solutions.
fn compatible_eul(eul: &mut [f32; 3], old: [f32; 3]) {
    const PI_THRESH: f32 = std::f32::consts::PI;
    const PI_X2: f32 = 2.0 * std::f32::consts::PI;
    let mut deul = [0.0f32; 3];
    for i in 0..3 {
        deul[i] = eul[i] - old[i];
        if deul[i] > PI_THRESH {
            eul[i] -= ((deul[i] / PI_X2) + 0.5).floor() * PI_X2;
            deul[i] = eul[i] - old[i];
        } else if deul[i] < -PI_THRESH {
            eul[i] += ((-deul[i] / PI_X2) + 0.5).floor() * PI_X2;
            deul[i] = eul[i] - old[i];
        }
    }
    let (mut j, mut k) = (1usize, 2usize);
    for i in 0..3 {
        if deul[i].abs() > std::f32::consts::PI
            && deul[j].abs() < std::f32::consts::FRAC_PI_2
            && deul[k].abs() < std::f32::consts::FRAC_PI_2
        {
            if deul[i] > 0.0 {
                eul[i] -= PI_X2;
            } else {
                eul[i] += PI_X2;
            }
        }
        j = k;
        k = i;
    }
}

/// `Matrix.to_euler(order, euler_compat)`: normalize the 3x3, take the compatible solution.
pub(super) fn mat3_to_euler(m: &Mat3, order: EulOrder, compat: Option<[f32; 3]>) -> [f32; 3] {
    let mut mat = *m;
    mat3_normalize(&mut mat);
    let (mut eul1, mut eul2) = mat3_normalized_to_eulo2(&mat, order);
    match compat {
        None => {
            let d1 = eul1[0].abs() + eul1[1].abs() + eul1[2].abs();
            let d2 = eul2[0].abs() + eul2[1].abs() + eul2[2].abs();
            if d1 > d2 { eul2 } else { eul1 }
        }
        Some(old) => {
            compatible_eul(&mut eul1, old);
            compatible_eul(&mut eul2, old);
            let d1 = (eul1[0] - old[0]).abs() + (eul1[1] - old[1]).abs() + (eul1[2] - old[2]).abs();
            let d2 = (eul2[0] - old[0]).abs() + (eul2[1] - old[1]).abs() + (eul2[2] - old[2]).abs();
            if d1 > d2 { eul2 } else { eul1 }
        }
    }
}

/// `mat3_normalized_to_quat_fast`: Mike Day's method, as `Matrix.to_quaternion` uses it.
fn mat3_normalized_to_quat_fast(m: &Mat3) -> [f32; 4] {
    let mut q = [0.0f32; 4];
    if m[2][2] < 0.0 {
        if m[0][0] > m[1][1] {
            let trace = 1.0 + m[0][0] - m[1][1] - m[2][2];
            let mut s = 2.0 * trace.sqrt();
            if m[1][2] < m[2][1] {
                s = -s;
            }
            q[1] = 0.25 * s;
            s = 1.0 / s;
            q[0] = (m[1][2] - m[2][1]) * s;
            q[2] = (m[0][1] + m[1][0]) * s;
            q[3] = (m[2][0] + m[0][2]) * s;
            if trace == 1.0 && q[0] == 0.0 && q[2] == 0.0 && q[3] == 0.0 {
                q[1] = 1.0;
            }
        } else {
            let trace = 1.0 - m[0][0] + m[1][1] - m[2][2];
            let mut s = 2.0 * trace.sqrt();
            if m[2][0] < m[0][2] {
                s = -s;
            }
            q[2] = 0.25 * s;
            s = 1.0 / s;
            q[0] = (m[2][0] - m[0][2]) * s;
            q[1] = (m[0][1] + m[1][0]) * s;
            q[3] = (m[1][2] + m[2][1]) * s;
            if trace == 1.0 && q[0] == 0.0 && q[1] == 0.0 && q[3] == 0.0 {
                q[2] = 1.0;
            }
        }
    } else if m[0][0] < -m[1][1] {
        let trace = 1.0 - m[0][0] - m[1][1] + m[2][2];
        let mut s = 2.0 * trace.sqrt();
        if m[0][1] < m[1][0] {
            s = -s;
        }
        q[3] = 0.25 * s;
        s = 1.0 / s;
        q[0] = (m[0][1] - m[1][0]) * s;
        q[1] = (m[2][0] + m[0][2]) * s;
        q[2] = (m[1][2] + m[2][1]) * s;
        if trace == 1.0 && q[0] == 0.0 && q[1] == 0.0 && q[2] == 0.0 {
            q[3] = 1.0;
        }
    } else {
        // The trace-positive branch: W is already non-negative, so no sign flip.
        let trace = 1.0 + m[0][0] + m[1][1] + m[2][2];
        let s = 2.0 * trace.sqrt();
        q[0] = 0.25 * s;
        let s = 1.0 / s;
        q[1] = (m[1][2] - m[2][1]) * s;
        q[2] = (m[2][0] - m[0][2]) * s;
        q[3] = (m[0][1] - m[1][0]) * s;
        if trace == 1.0 && q[1] == 0.0 && q[2] == 0.0 && q[3] == 0.0 {
            q[0] = 1.0;
        }
    }
    let length_squared = q[0] * q[0] + q[1] * q[1] + q[2] * q[2] + q[3] * q[3];
    if (length_squared - 1.0).abs() >= 0.0002 * 3.0 {
        let length = length_squared.sqrt();
        for value in q.iter_mut() {
            *value /= length;
        }
    }
    q
}

/// `mat3_normalized_to_quat`: undo a mirrored matrix, then extract.
fn mat3_normalized_to_quat(m: &Mat3) -> [f32; 4] {
    let mut mat = *m;
    let det = mat3_determinant(&mat);
    if !det.is_finite() {
        mat = [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]];
    } else if det < 0.0 {
        for column in mat.iter_mut() {
            for value in column.iter_mut() {
                *value = -*value;
            }
        }
    }
    mat3_normalized_to_quat_fast(&mat)
}

/// `Matrix.to_quaternion()` for a 4x4: normalize the 3x3 part and extract.
pub(super) fn mat4_to_quaternion(m: &Mat4) -> [f32; 4] {
    let mut mat = mat4_to_mat3(m);
    mat3_normalize(&mut mat);
    mat3_normalized_to_quat(&mat)
}

/// `bpy.utils.escape_identifier`.
pub(super) fn escape_identifier(name: &str) -> String {
    name.replace('\\', "\\\\").replace('"', "\\\"")
}

// --- option parsing (bpy.ops kwargs) -------------------------------------------------------

/// Refuse keywords the operator does not declare, as bpy's RNA does.
pub(super) fn check_keys(options: &Value, allowed: &[&str]) -> Result<(), String> {
    if let Some(map) = options.as_object() {
        for key in map.keys() {
            if !allowed.contains(&key.as_str()) {
                return Err(format!("got an unexpected keyword argument '{key}'"));
            }
        }
    }
    Ok(())
}

pub(super) fn opt_bool(options: &Value, key: &str, default: bool) -> Result<bool, String> {
    match options.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(value) => value
            .as_bool()
            .ok_or_else(|| format!("'{key}' expects a boolean")),
    }
}

pub(super) fn opt_int(options: &Value, key: &str, default: i32) -> Result<i32, String> {
    match options.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(value) => value
            .as_i64()
            .and_then(|v| i32::try_from(v).ok())
            .ok_or_else(|| format!("'{key}' expects an integer")),
    }
}

pub(super) fn opt_float(options: &Value, key: &str, default: f64) -> Result<f64, String> {
    match options.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(value) => value
            .as_f64()
            .ok_or_else(|| format!("'{key}' expects a number")),
    }
}

pub(super) fn opt_string(options: &Value, key: &str, default: &str) -> Result<String, String> {
    match options.get(key) {
        None | Some(Value::Null) => Ok(default.to_string()),
        Some(value) => value
            .as_str()
            .map(str::to_string)
            .ok_or_else(|| format!("'{key}' expects a string")),
    }
}

pub(super) fn enum_value(
    options: &Value,
    key: &str,
    default: &str,
    items: &[&str],
) -> Result<String, String> {
    let value = opt_string(options, key, default)?;
    if items.contains(&value.as_str()) {
        Ok(value)
    } else {
        Err(format!(
            "enum \"{value}\" not found in ('{}')",
            items.join("', '")
        ))
    }
}

/// `bpy.path.display_name_from_filepath`: the basename without its extension.
pub(super) fn display_name_from_filepath(path: &str) -> String {
    let name = path.rsplit(['/', '\\']).next().unwrap_or(path);
    match name.rfind('.') {
        Some(index) if index > 0 => name[..index].to_string(),
        _ => name.to_string(),
    }
}
