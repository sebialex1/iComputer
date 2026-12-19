//! Semantic lowering for affine ES 1.00 mesh shaders.
use std::collections::HashMap;

#[derive(Clone, Copy, Debug)]
pub(super) enum PositionLayout {
    Vec4,
    Vec3 { w: f32 },
    Vec2 { z: f32, w: f32 },
}

impl PositionLayout {
    pub(super) fn expand(self, [x, y, z, w]: [f32; 4]) -> [f32; 4] {
        match self {
            Self::Vec4 => [x, y, z, w],
            Self::Vec3 { w } => [x, y, z, w],
            Self::Vec2 { z, w } => [x, y, z, w],
        }
    }
}

#[derive(Clone, Debug)]
pub(super) enum MeshColor {
    White,
    Attribute(usize),
    Uniform(String),
}

#[derive(Clone, Debug)]
pub(super) struct MeshTexture {
    pub(super) uv: usize,
    pub(super) sampler: String,
}

#[derive(Clone, Debug)]
pub(super) struct MeshPlan {
    pub(super) position: usize,
    pub(super) layout: PositionLayout,
    pub(super) color: MeshColor,
    pub(super) texture: Option<MeshTexture>,
    pub(super) matrix: Option<String>,
}
fn active_es100(mut s: &str) -> Option<String> {
    if !s.is_ascii() {
        return None;
    }
    let mut clean = String::with_capacity(s.len());
    while !s.is_empty() {
        if let Some(t) = s.strip_prefix("//") {
            s = t.find('\n').map_or("", |i| &t[i..]);
        } else if let Some(t) = s.strip_prefix("/*") {
            let (comment, tail) = t.split_once("*/")?;
            clean.push(' ');
            clean.extend(comment.bytes().filter(|&b| b == b'\n').map(|_| '\n'));
            s = tail;
        } else {
            clean.push(s.as_bytes()[0] as char);
            s = &s[1..];
        }
    }
    let mut out = String::new();
    let mut live = true;
    let mut branches = Vec::<(bool, bool, bool)>::new();
    for line in clean.lines() {
        let line = line.trim();
        if let Some(directive) = line.strip_prefix('#') {
            let words: String = directive
                .chars()
                .filter(|c| !c.is_ascii_whitespace())
                .collect();
            match words.as_str() {
                "version100" if branches.is_empty() => {}
                "ifdefGL_ES" | "ifndefGL_ES" | "ifdefined(GL_ES)" | "if!defined(GL_ES)" => {
                    let yes = matches!(words.as_str(), "ifdefGL_ES" | "ifdefined(GL_ES)");
                    if branches.len() >= 16 {
                        return None;
                    }
                    branches.push((live, yes, false));
                    live &= yes;
                }
                "else" => {
                    let (parent, yes, seen) = branches.last_mut()?;
                    if *seen {
                        return None;
                    }
                    *seen = true;
                    live = *parent && !*yes;
                }
                "endif" => {
                    live = branches.pop()?.0;
                }
                _ => return None,
            }
        } else if live {
            out.push_str(line);
            out.push('\n');
        }
    }
    branches.is_empty().then_some(out)
}

fn tokens(mut s: &str) -> Vec<&str> {
    let mut out = Vec::new();
    loop {
        s = s.trim_start();
        if s.is_empty() {
            return out;
        }
        let count = s
            .bytes()
            .take_while(|b| b.is_ascii_alphanumeric() || matches!(*b, b'_' | b'.'))
            .count()
            .max(1);
        let (token, tail) = s.split_at(count);
        out.push(token);
        s = tail;
    }
}

#[derive(Default)]
struct Stage<'a> {
    attrs: HashMap<&'a str, &'a str>,
    attribute_order: Vec<&'a str>,
    vary: HashMap<&'a str, &'a str>,
    uniforms: HashMap<&'a str, &'a str>,
    assignments: HashMap<&'a str, Vec<&'a str>>,
}

fn parse<'a>(mut t: &[&'a str]) -> Option<Stage<'a>> {
    let mut stage = Stage::default();
    let precision = |v: &str| matches!(v, "lowp" | "mediump" | "highp");
    while t.first().copied()? != "void" {
        let i = t.iter().position(|&x| x == ";")?;
        let (decl, tail) = t.split_at(i);
        t = &tail[1..];
        if matches!(decl,["precision",p,_] if precision(p)) {
            continue;
        }
        let (class, ty, name) = match decl {
            [class, ty, name] => (*class, *ty, *name),
            [class, p, ty, name] if precision(p) => (*class, *ty, *name),
            _ => return None,
        };
        if class == "attribute" {
            stage.attribute_order.push(name);
        }
        let table = match class {
            "attribute" => &mut stage.attrs,
            "varying" => &mut stage.vary,
            "uniform" => &mut stage.uniforms,
            _ => return None,
        };
        if table.insert(name, ty).is_some() {
            return None;
        }
    }
    t = t.strip_prefix(&["void", "main", "(", ")", "{"])?;
    while t != ["}"] {
        let i = t.iter().position(|&x| x == ";")?;
        let (stmt, tail) = t.split_at(i);
        let [lhs, "=", rhs @ ..] = stmt else {
            return None;
        };
        if rhs.is_empty() || stage.assignments.insert(*lhs, rhs.to_vec()).is_some() {
            return None;
        }
        t = &tail[1..];
    }
    Some(stage)
}

#[derive(Clone, Copy)]
enum VaryingInput<'a> {
    Attribute(&'a str),
    Uniform(&'a str),
}

fn attribute_locations<'a>(
    vs: &Stage<'a>,
    bindings: &HashMap<u32, String>,
    active: [Option<&'a str>; 3],
) -> Result<HashMap<&'a str, usize>, &'static str> {
    let mut occupied = [false; super::vertex_attributes::MAX_ATTRS];
    let mut locations = HashMap::new();
    for (&slot, name) in bindings {
        if let Some(name) = active.into_iter().flatten().find(|&v| v == name) {
            let Some(used) = occupied.get_mut(slot as usize) else {
                return Err("active attribute binding is out of range");
            };
            if *used || locations.insert(name, slot as usize).is_some() {
                return Err("conflicting active attribute bindings");
            }
            *used = true;
        }
    }
    // Explicit locations for inactive names do not affect the linked shader.
    // Allocate unbound active inputs in declaration order, at the lowest free slot.
    for &name in &vs.attribute_order {
        if active.contains(&Some(name)) && !locations.contains_key(name) {
            let Some(slot) = occupied.iter().position(|used| !*used) else {
                return Err("not enough locations for active vertex attributes");
            };
            occupied[slot] = true;
            locations.insert(name, slot);
        }
    }
    Ok(locations)
}

pub(super) fn lower(
    vertex: &str,
    fragment: &str,
    attrs: &HashMap<u32, String>,
) -> Result<MeshPlan, &'static str> {
    let vs = active_es100(vertex).ok_or("unsupported vertex preprocessing")?;
    let fs = active_es100(fragment).ok_or("unsupported fragment preprocessing")?;
    let vs = parse(&tokens(&vs)).ok_or("unsupported vertex shader statements or declarations")?;
    let fs = parse(&tokens(&fs)).ok_or("unsupported fragment shader statements or declarations")?;
    let position_expr = vs
        .assignments
        .get("gl_Position")
        .ok_or("vertex shader has no gl_Position assignment")?;
    let (matrix, position_expr) = match position_expr.as_slice() {
        [matrix, "*", rhs @ ..] if vs.uniforms.get(matrix) == Some(&"mat4") => {
            (Some((*matrix).into()), rhs)
        }
        rhs => (None, rhs),
    };
    let finite = |literal: &str| literal.parse::<f32>().ok().filter(|v| v.is_finite());
    let (position, layout) = match position_expr {
        [p] if vs.attrs.get(p) == Some(&"vec4") => (*p, PositionLayout::Vec4),
        ["vec4", "(", p, ",", w, ")"] if vs.attrs.get(p) == Some(&"vec3") => (
            *p,
            PositionLayout::Vec3 {
                w: finite(w).ok_or("unsupported clip-space w expression")?,
            },
        ),
        ["vec4", "(", p, ",", z, ",", w, ")"] if vs.attrs.get(p) == Some(&"vec2") => (
            *p,
            PositionLayout::Vec2 {
                z: finite(z).ok_or("unsupported clip-space z expression")?,
                w: finite(w).ok_or("unsupported clip-space w expression")?,
            },
        ),
        _ => return Err("unsupported position expression (expected attribute with optional mat4)"),
    };
    // Validate all extra vertex outputs even when the fragment stage doesn't
    // read them. A uniform copied to each vertex remains uniform after interpolation.
    let varying_input = |name: &str, ty: &str| {
        let [input] = vs.assignments.get(name)?.as_slice() else {
            return None;
        };
        if vs.vary.get(name).copied() != Some(ty) {
            return None;
        }
        if vs.attrs.get(*input).copied() == Some(ty) {
            Some(VaryingInput::Attribute(input))
        } else if vs.uniforms.get(*input).copied() == Some(ty) {
            Some(VaryingInput::Uniform(input))
        } else {
            None
        }
    };
    for (&name, rhs) in &vs.assignments {
        match name {
            "gl_Position" => {}
            // All retained primitives are triangles. A point size has no
            // effect on them; accept only a simple well-typed assignment.
            "gl_PointSize" => match rhs.as_slice() {
                [size] if vs.uniforms.get(size) == Some(&"float") || finite(size).is_some() => {}
                _ => return Err("unsupported point-size expression"),
            },
            _ if vs
                .vary
                .get(name)
                .is_some_and(|ty| varying_input(name, ty).is_some()) => {}
            _ => return Err("unsupported vertex varying assignment"),
        }
    }
    let linked_input = |name: &str, ty: &str| {
        if fs.vary.get(name).copied() != Some(ty) {
            return None;
        }
        varying_input(name, ty)
    };

    let fragment_expr = fs
        .assignments
        .get("gl_FragColor")
        .filter(|_| fs.assignments.len() == 1)
        .ok_or("unsupported fragment output assignments")?;
    let (texture, color_term) = match fragment_expr.as_slice() {
        ["texture2D", "(", s, ",", u, ")"] => (Some((*s, *u)), None),
        ["texture2D", "(", s, ",", u, ")", "*", c] | [c, "*", "texture2D", "(", s, ",", u, ")"] => {
            (Some((*s, *u)), Some(*c))
        }
        [c] => (None, Some(*c)),
        _ => return Err("unsupported fragment color expression"),
    };
    let texture = if let Some((sampler, coord)) = texture {
        if fs.uniforms.get(sampler).copied() != Some("sampler2D") {
            return Err("texture source is not a sampler2D uniform");
        }
        let Some(VaryingInput::Attribute(uv)) = linked_input(coord, "vec2") else {
            return Err("texture coordinate has no linked vec2 attribute");
        };
        Some((uv, sampler))
    } else {
        None
    };
    let color = match color_term {
        None => None,
        Some(c) if fs.uniforms.get(c).copied() == Some("vec4") => Some(VaryingInput::Uniform(c)),
        Some(c) => {
            Some(linked_input(c, "vec4").ok_or("color has no linked vec4 attribute or uniform")?)
        }
    };
    let color_attr = match color {
        Some(VaryingInput::Attribute(name)) => Some(name),
        _ => None,
    };
    let locations = attribute_locations(
        &vs,
        attrs,
        [Some(position), color_attr, texture.map(|v| v.0)],
    )?;
    let location = |name: &str| {
        locations
            .get(name)
            .copied()
            .ok_or("active vertex attribute has no linked location")
    };
    let texture = if let Some((uv, sampler)) = texture {
        Some(MeshTexture {
            uv: location(uv)?,
            sampler: sampler.into(),
        })
    } else {
        None
    };
    let color = match color {
        None => MeshColor::White,
        Some(VaryingInput::Attribute(name)) => MeshColor::Attribute(location(name)?),
        Some(VaryingInput::Uniform(name)) => MeshColor::Uniform(name.into()),
    };
    Ok(MeshPlan {
        position: location(position)?,
        layout,
        color,
        texture,
        matrix,
    })
}
#[cfg(test)]
mod tests {
    use super::*;

    fn locations() -> HashMap<u32, String> {
        [(5, "p"), (2, "c"), (7, "uv")]
            .into_iter()
            .map(|(slot, name)| (slot, name.into()))
            .collect()
    }

    #[test]
    fn lower_accepts_affine_solid_uniform_color() {
        lower(
            "attribute vec2 p; void main(){gl_Position=vec4(p,0.0,1.0);}",
            "precision mediump float; uniform vec4 tint; void main(){gl_FragColor=tint;}",
            &locations(),
        )
        .expect("direct position and a solid color uniform");
    }

    #[test]
    fn lower_accepts_affine_vertex_color() {
        lower(
            "attribute vec4 p; attribute vec4 c; uniform mat4 world; varying lowp vec4 shade; void main(){gl_Position=world*p; shade=c;}",
            "precision mediump float; varying lowp vec4 shade; void main(){gl_FragColor=shade;}",
            &locations(),
        ).expect("matrix position and interpolated vertex color");
    }

    #[test]
    fn lower_accepts_unmodulated_texture_with_unused_color_varying() {
        lower(
            "attribute vec4 p; attribute vec4 c; attribute vec2 uv; varying vec2 coord; varying vec4 shade; void main(){gl_Position=p; shade=c; coord=uv;}",
            "precision mediump float; uniform sampler2D page; varying vec2 coord; void main(){gl_FragColor=texture2D(page,coord);}",
            &locations(),
        ).expect("texture sample alone, with an unused vertex varying");
    }

    #[test]
    fn lower_accepts_point_metadata_and_vertex_uniform_color_with_inactive_binding() {
        let bindings = HashMap::from([(0, "inactive_name".into())]);
        let mesh = lower(
            "attribute vec4 unused; attribute vec4 position; uniform mat4 camera; uniform float dotSize; uniform vec4 dye; varying lowp vec4 shade; void main(){gl_Position=camera*position; gl_PointSize=dotSize; shade=dye;}",
            "precision mediump float; varying lowp vec4 shade; void main(){gl_FragColor=shade;}",
            &bindings,
        ).expect("point size does not affect a triangle, and the varying is uniform");
        assert_eq!(mesh.position, 0);
        assert_eq!(mesh.matrix.as_deref(), Some("camera"));
        assert!(matches!(mesh.color, MeshColor::Uniform(name) if name == "dye"));
        assert!(mesh.texture.is_none());
    }
}
