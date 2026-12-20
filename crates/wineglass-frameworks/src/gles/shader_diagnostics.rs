//! Opt-in draw diagnostics. This module never executes or lowers guest GLSL.
use super::{Program, UniformValue};

const MAX_SOURCE: usize = 65_536;
const MAX_GUARDS: usize = 32;

#[derive(Debug, PartialEq)]
enum Observed {
    DefaultZero,
    Int(i32),
    Floats(Vec<f32>),
    OtherShape,
}

#[derive(Debug, PartialEq)]
struct Sampler {
    name: String,
    unit: Option<u32>,
    texture: Option<(u32, Option<[usize; 2]>)>,
}

#[derive(Debug, PartialEq)]
struct Report {
    guards: Vec<(String, Observed)>,
    samplers: Vec<Sampler>,
    more_guards: bool,
}

use std::collections::{BTreeMap, HashSet};
use std::sync::{
    atomic::{AtomicU32, Ordering},
    OnceLock,
};

const MAX_SAMPLERS: usize = 4;
const MAX_TOKENS: usize = 16_384;
const MAX_TRACES: u32 = 16;
static ENABLED: OnceLock<bool> = OnceLock::new();
static TRACES: AtomicU32 = AtomicU32::new(0);

pub(super) fn log(
    program: &Program,
    program_id: u32,
    fragment: &str,
    selector: &str,
    framebuffer: u32,
    draw_reason: &'static str,
    texture: impl FnMut(u32) -> (u32, Option<[usize; 2]>),
) {
    if !*ENABLED.get_or_init(|| std::env::var_os("WINEGLASS_SHADER_DRAW_TRACE").is_some())
        || TRACES.load(Ordering::Relaxed) >= MAX_TRACES
        || program.trace_reported.swap(true, Ordering::Relaxed)
        || TRACES.fetch_add(1, Ordering::Relaxed) >= MAX_TRACES
    {
        return;
    }
    let affine_reason = program
        .mesh_error
        .unwrap_or("shader has no supported affine mesh plan");
    let plan = program.neutral_mesh.as_ref().map(|plan| {
        let p = &plan.proof;
        let (blockers, omitted) = p.unsupported_guard_report(|name, boolean, lanes| {
            program.neutral_guard_value(name, boolean, lanes)
        });
        (p.has_shock_line(), p.has_chromatic(), blockers, omitted)
    });
    let enabled = super::sampled_uv_effects_enabled();

    let Some(report) = summarize(program, fragment, texture) else {
        eprintln!(
            "[gles:shader-draw] selector={selector} program={program_id} framebuffer={framebuffer} draw_reason={draw_reason:?} affine_reason={affine_reason:?} uv_effects_opt_in={enabled} guarded_plan={plan:?} fragment_bytes={} summary=outside bounded lexical trace",
            fragment.len()
        );
        return;
    };
    eprintln!(
        "[gles:shader-draw] selector={selector} program={program_id} framebuffer={framebuffer} draw_reason={draw_reason:?} affine_reason={affine_reason:?} uv_effects_opt_in={enabled} guarded_plan={plan:?} fragment_bytes={} guard_candidates={:?} more_guards={} samplers={:?}",
        fragment.len(), report.guards, report.more_guards, report.samplers
    );
}

// Diagnostics only: this token view is not a GLSL parser or semantic proof.
// It finds directly used uniforms in conditional expressions; dependencies
// mediated by local variables, macros, or helper calls are intentionally not
// attributed. Comments are never considered and no source is logged.
fn lex(mut source: &str) -> Option<Vec<&str>> {
    if source.len() > MAX_SOURCE || !source.is_ascii() {
        return None;
    }
    let mut tokens = Vec::new();
    loop {
        source = source.trim_start();
        if source.is_empty() {
            return Some(tokens);
        }
        if let Some(comment) = source.strip_prefix("//") {
            source = comment.find('\n').map_or("", |n| &comment[n..]);
            continue;
        }
        if let Some(comment) = source.strip_prefix("/*") {
            source = comment.split_once("*/")?.1;
            continue;
        }
        if tokens.len() >= MAX_TOKENS {
            return None;
        }
        let count = source
            .bytes()
            .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_')
            .count()
            .max(1);
        let (token, tail) = source.split_at(count);
        tokens.push(token);
        source = tail;
    }
}

fn is_name(s: &str) -> bool {
    s.len() <= 64
        && s.as_bytes()
            .first()
            .is_some_and(|b| b.is_ascii_alphabetic() || *b == b'_')
        && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

fn value<'a>(p: &'a Program, name: &str) -> Option<&'a UniformValue> {
    let location = p.uniforms.iter().position(|v| v == name)? as i32;
    p.values.get(&location)
}

fn summarize(
    p: &Program,
    source: &str,
    mut texture: impl FnMut(u32) -> (u32, Option<[usize; 2]>),
) -> Option<Report> {
    let tokens = lex(source)?;
    let mut declarations = BTreeMap::new();
    let mut samplers = Vec::new();
    for (i, &token) in tokens.iter().enumerate() {
        if token != "uniform" {
            continue;
        }
        let tail = &tokens[i + 1..];
        // Allow one optional precision token, including an object-like macro.
        // Track scalar/vector uniforms and simple sampler declarations only.
        let ty = |s| {
            matches!(
                s,
                "bool"
                    | "int"
                    | "float"
                    | "bvec2"
                    | "bvec3"
                    | "bvec4"
                    | "ivec2"
                    | "ivec3"
                    | "ivec4"
                    | "vec2"
                    | "vec3"
                    | "vec4"
                    | "sampler2D"
            )
        };
        let (kind, name) = match tail {
            [kind, name, ";", ..] if ty(*kind) => (*kind, *name),
            [precision, kind, name, ";", ..] if is_name(precision) && ty(*kind) => (*kind, *name),
            _ => continue,
        };
        if !is_name(name) || declarations.insert(name, kind).is_some() {
            continue;
        }
        if kind == "sampler2D" && samplers.len() < MAX_SAMPLERS {
            let unit = match value(p, name) {
                None => Some(0), // GLES initializes sampler uniforms to zero on link.
                Some(UniformValue::Int(unit)) if (0..8).contains(unit) => Some(*unit as u32),
                _ => None,
            };
            samplers.push(Sampler {
                name: name.into(),
                unit,
                texture: unit.map(&mut texture),
            });
        }
    }

    let mut guards = Vec::new();
    let mut names = HashSet::new();
    let mut more_guards = false;
    let mut nesting = 0usize;
    let mut pending = false;
    for &token in &tokens {
        match token {
            "if" | "while" | "for" if nesting == 0 => pending = true,
            "(" if pending => {
                nesting = 1;
                pending = false;
            }
            "(" if nesting != 0 => nesting += 1,
            ")" if nesting != 0 => nesting -= 1,
            name if nesting != 0 && declarations.contains_key(name) && names.insert(name) => {
                if guards.len() >= MAX_GUARDS {
                    more_guards = true;
                    break;
                }
                let observed = match value(p, name) {
                    None => Observed::DefaultZero,
                    Some(UniformValue::Int(x)) => Observed::Int(*x),
                    Some(UniformValue::Floats(v)) if (1..=4).contains(&v.len()) => {
                        Observed::Floats(v.clone())
                    }
                    _ => Observed::OtherShape,
                };
                guards.push((name.into(), observed));
            }
            _ => pending = false,
        }
    }
    Some(Report {
        guards,
        samplers,
        more_guards,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn only_actual_guard_uniforms_and_real_bound_sampler_units_are_reported() {
        let source = r#"
          #ifdef GL_ES
          precision mediump float;
          #endif
          uniform sampler2D s;
          uniform float u_unused;
          uniform vec2 u_offset;
          uniform bool u_on;
          uniform PRECISION float u_warp;
          // if (u_unused > 0) {}
          /* if (u_unused > 0) {} */
          void main() {
            if ((u_on && u_offset.x != 0.0) || u_warp > 0.0) {
              gl_FragColor = texture2D(s, vec2(0.0));
            }
          }
        "#;
        let p = Program {
            uniforms: vec!["s".into(), "u_on".into(), "u_offset".into()],
            values: HashMap::from([
                (0, UniformValue::Int(3)),
                (1, UniformValue::Int(1)),
                (2, UniformValue::Floats(vec![0.25, 0.0])),
            ]),
            ..Program::default()
        };
        let report = summarize(&p, source, |unit| {
            assert_eq!(unit, 3);
            (88, Some([1600, 900]))
        })
        .expect("valid bounded fragment summary");
        assert_eq!(
            report.guards,
            [
                ("u_on".into(), Observed::Int(1)),
                ("u_offset".into(), Observed::Floats(vec![0.25, 0.0])),
                ("u_warp".into(), Observed::DefaultZero),
            ]
        );
        assert_eq!(
            report.samplers,
            [Sampler {
                name: "s".into(),
                unit: Some(3),
                texture: Some((88, Some([1600, 900])))
            }]
        );
    }

    #[test]
    fn untouched_sampler_uses_unit_zero_but_invalid_sampler_does_not_guess() {
        let source = "uniform sampler2D s; void main() { gl_FragColor = texture2D(s, vec2(0.0)); }";
        let mut p = Program::default();
        assert_eq!(
            summarize(&p, source, |u| {
                assert_eq!(u, 0);
                (9, Some([3, 5]))
            })
            .unwrap()
            .samplers[0]
                .unit,
            Some(0)
        );
        p.uniforms.push("s".into());
        p.values.insert(0, UniformValue::Int(32));
        assert_eq!(
            summarize(&p, source, |_| panic!(
                "invalid unit must not query a texture"
            ))
            .unwrap()
            .samplers[0]
                .texture,
            None
        );
    }

    #[test]
    fn source_size_guard_count_and_report_value_length_are_bounded() {
        let mut p = Program::default();
        p.uniforms.push("u0".into());
        p.values.insert(0, UniformValue::Floats(vec![2.0; 9]));
        let many: String = (0..100)
            .map(|i| format!("uniform float u{i};\n"))
            .chain(std::iter::once("void main() {\n".into()))
            .chain((0..100).map(|i| format!("if (u{i} > 0.0) {{}}\n")))
            .chain(std::iter::once("}\n".into()))
            .collect();
        let report = summarize(&p, &many, |_| unreachable!()).unwrap();
        assert_eq!(report.guards.len(), MAX_GUARDS);
        assert!(report.more_guards);
        assert_eq!(report.guards[0].1, Observed::OtherShape);
        assert!(summarize(&p, &" ".repeat(MAX_SOURCE + 1), |_| unreachable!()).is_none());
    }
}
