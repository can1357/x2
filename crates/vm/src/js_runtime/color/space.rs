//! CSS Color 4 conversion matrices and transfer functions. Keep intermediate coordinates
//! in f32: Bun prints their shortest round-tripping decimal, not a rounded f64 calculation.
use std::fmt::{self, Display};
use std::io::Write;
use abi::Value;
use objects::{PyResult, Rt};
use super::Format;

type V = [f32; 3];
type Matrix = [V; 3];
fn mul(m: &Matrix, [x,y,z]: V) -> V { m.map(|[a,b,c]| a*x+b*y+c*z) }
const RGB_XYZ: Matrix = [[0.4123908,0.35758433,0.1804808],[0.212639,0.71516865,0.07219232],[0.019330818,0.11919478,0.95053214]];
const XYZ_RGB: Matrix = [[3.24097,-1.5373832,-0.49861076],[-0.96924365,1.8759675,0.04155506],[0.05563008,-0.20397696,1.0569715]];
const TO_D50: Matrix = [[1.0479298,0.022946794,-0.05019223],[0.029627815,0.99043447,-0.017073825],[-0.009243058,0.015055145,0.75187427]];
const TO_D65: Matrix = [[0.955473423,-0.0230985377,0.063259311],[-0.0283697061,1.00999546,0.0210413989],[0.012314002,-0.020507697,1.3303659]];
const D50: V = [(0.3457_f64/0.3585) as f32,1.,((1.0_f64-0.3457-0.3585)/0.3585) as f32];
const EPSILON: f32 = 216.0/24389.0;
const K: f32 = 24389.0/27.0;

fn expand(c:f32) -> f32 {
    if c.abs() < 0.04045 {c / 12.92} else { c.signum() * ((c.abs()+0.055)/1.055).powf(2.4) }
}
fn compress(c:f32) -> f32 {
    if c.abs() <= 0.0031308 {12.92*c} else {c.signum() * (1.055*c.abs().powf(1.0/2.4)-0.055)}
}
fn xyz_lab(xyz: V) -> V {
    let f = |v:f32| if v>EPSILON {v.cbrt()} else {(K*v+16.0)/116.0};
    let [x,y,z]=xyz;
    let (fx,fy,fz)=(f(x/D50[0]),f(y),f(z/D50[2]));
    [(116.0*fy-16.0)/100.0,500.0*(fx-fy),200.0*(fy-fz)]
}
fn lab_xyz([l,a,b]: V) -> V {
    let l = l*100.0;
    let fy=(l+16.0)/116.0;
    let inv = |c:f32| { let cube=c.powf(3.0); if cube>EPSILON {cube} else {(116.0*c-16.0)/K} };
    [inv(a/500.0+fy)*D50[0], if l>K*EPSILON {fy.powf(3.0)} else {l/K}, inv(fy-b/200.0)*D50[2]]
}
fn rgb_xyz(rgb: V) -> V { mul(&RGB_XYZ,rgb.map(expand)) }
fn xyz_rgb(xyz: V) -> V { mul(&XYZ_RGB,xyz).map(compress) }
pub(super) fn rgb_lab(rgb: V) -> V { xyz_lab(mul(&TO_D50,rgb_xyz(rgb))) }

fn xyz_oklab(xyz:V) -> V {
    const LMS: Matrix = [[0.819022417,0.36190626,-0.12887378],[0.0329836681,0.929286838,0.0361446664],[0.0481772013,0.26423952,0.633547843]];
    const OKLAB: Matrix = [[0.21045426,0.7936178,-0.004072047],[1.9779985,-2.4285922,0.4505937],[0.025904037,0.78277177,-0.80867577]];
    mul(&OKLAB,mul(&LMS,xyz).map(f32::cbrt))
}
fn oklab_xyz(lab:V) -> V {
    const LMS: Matrix = [[1.,0.3963378,0.21580376],[1.,-0.105561346,-0.06385417],[1.,-0.089484185,-1.2914855]];
    const XYZ: Matrix = [[1.22687984,-0.557815015,0.281391054],[-0.0405757613,1.11228681,-0.0717110634],[-0.0763729513,-0.421493322,1.58692408]];
    mul(&XYZ,mul(&LMS,lab).map(|c| c.powf(3.0)))
}
fn in_gamut(rgb:V)->bool { rgb.iter().all(|v| (0.0..=1.0).contains(v)) }
fn rectangular([l,c,h]:V)->V {
    let h=h*std::f32::consts::PI/180.0;
    [l,c*h.cos(),c*h.sin()]
}
fn gamut(rgb:V) -> V {
    if in_gamut(rgb) {return rgb;}
    let [l,a,b]=xyz_oklab(rgb_xyz(rgb));
    if l<0.00001 || (l-1.0).abs()<0.00001 || l>1.0 {
        return xyz_rgb(oklab_xyz([if l<0.00001 {0.0} else {1.0},0.0,0.0]));
    }
    let mut high=(a*a+b*b).sqrt();
    let mut low=0.0;
    let hue=(b.atan2(a)*180.0/std::f32::consts::PI).rem_euclid(360.0);
    let mut chroma=high;
    loop {
        let current=rectangular([l,chroma,hue]);
        let candidate=xyz_rgb(oklab_xyz(current));
        if in_gamut(candidate) && chroma != high {low=chroma;} else {
            let clipped=candidate.map(|v| v.clamp(0.0,1.0));
            let [x,y,z]=xyz_oklab(rgb_xyz(clipped));
            if (x-current[0]).powi(2)+(y-current[1]).powi(2)+(z-current[2]).powi(2) < 0.02_f32.powi(2) {return clipped;}
            high=chroma;
        }
        let mid=(low+high)/2.0;
        if !(high-low>0.00001) || mid==low || mid==high {return candidate;}
        chroma=mid;
    }
}

pub(super) fn hsl([r,g,b]:V)->V {
    let max=r.max(g).max(b); let min=r.min(g).min(b); let l=(min+max)/2.0; let d=max-min;
    if d==0.0 {return [0.0,0.0,l*100.0];}
    let h=if max==r {(g-b)/d+if g<b {6.0} else {0.0}} else if max==g {(b-r)/d+2.0} else {(r-g)/d+4.0};
    let s=if l==0.0 || l==1.0 {0.0} else {(max-l)/l.min(1.0-l)};
    [h*60.0,s*100.0,l*100.0]
}

/// The CSS printer keeps six significant digits and omits leading fractional zeros.
struct CssNumber(f32);
impl Display for CssNumber {
    fn fmt(&self,f:&mut fmt::Formatter<'_>)->fmt::Result {
        let v=self.0;
        if v.is_nan() {return f.write_str("none");}
        if v==0.0 {return f.write_str("0");}
        let abs=f64::from(v.abs().min(f32::MAX));
        let e=abs.log10().floor() as i32;
        let scientific=!( -6..21).contains(&e);
        let x=if scientific {abs/10.0_f64.powi(e)} else {abs};
        let prec=if scientific {5} else {5-e};
        let mut buf=[0u8;64];
        let mut out=&mut buf[..];
        if prec<0 {let scale=10.0_f64.powi(-prec);write!(out,"{:.0}",(x/scale).round()*scale)}
        else {write!(out,"{:.*}",prec as usize,x)}.map_err(|_|fmt::Error)?;
        let n=64-out.len();
        let mut s=std::str::from_utf8(&buf[..n]).expect("decimal ASCII");
        if s.contains('.') {s=s.trim_end_matches('0').trim_end_matches('.');}
        if v<0.0 {f.write_str("-")?;if scientific && abs<1.0 {f.write_str("-")?;}}
        f.write_str(s.strip_prefix("0.").map_or(s, |_| &s[1..]))?;
        if scientific {write!(f,"e{e}")?;}
        Ok(())
    }
}

struct SpaceCss<'a>(&'a str,[f32;4],bool);
impl Display for SpaceCss<'_> {
    fn fmt(&self,f:&mut fmt::Formatter<'_>)->fmt::Result {
        let [l,a,b,alpha]=self.1;
        if self.2 {
            write!(f,"{}({}",self.0,CssNumber(l*100.0))?;
            if !l.is_nan() {f.write_str("%")?;}
        } else {write!(f,"color({} {}",self.0,CssNumber(l))?;}
        write!(f," {} {}",CssNumber(a),CssNumber(b))?;
        if alpha.is_nan() || (alpha-1.0).abs()>f32::EPSILON {write!(f," / {}",CssNumber(alpha))?;}
        f.write_str(")")
    }
}

pub(super) fn render(rt:&mut Rt,space:&str,coords:[f32;4],format:Format)->PyResult<Value> {
    if format==Format::Empty {return objects::string::from_latin1(rt,b"");}
    let lab_family=matches!(space,"lab"|"oklab"|"lch"|"oklch");
    if !lab_family || format==Format::Css {return super::text(rt,format_args!("{}",SpaceCss(space,coords,lab_family)));}
    let [l,a,b,alpha]=coords.map(|v| if v.is_nan() {0.0} else {v});
    let rect=if matches!(space,"lch"|"oklch") {rectangular([l,a,b])} else {[l,a,b]};
    let ok=matches!(space,"oklab"|"oklch");
    if format==Format::Lab {return super::lab_text(rt,if ok {xyz_lab(mul(&TO_D50,oklab_xyz(rect)))} else {rect});}
    let rgb=gamut(xyz_rgb(if ok {oklab_xyz(rect)} else {mul(&TO_D65,lab_xyz(rect))}));
    if format==Format::Hsl {return super::hsl_text(rt,rgb);}
    let [r,g,b]=rgb.map(|v| (v*255.0).round() as u8);
    super::render(rt,[r,g,b,(alpha*255.0).round() as u8],format)
}
