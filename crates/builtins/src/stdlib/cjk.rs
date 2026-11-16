//! CJK codecs. Regenerate tables with `python3.14 generate_cjk.py`.

use abi::Value;
use objects::string::Str;
use objects::{BuiltinType, Exc, Gc, MethodDef, NativeFn, PyResult, Rt, Type, TypeFlags, attribute, buffer, bytes, call, container, instance, int, intern, number, repr, string, tuple, typeops};
use vm::{TypeKey, VmThread};
use crate::module;

pub static CODEC: TypeKey = TypeKey::new("_multibytecodec.MultibyteCodec");
pub static ENCODER: TypeKey = TypeKey::new("_multibytecodec.MultibyteIncrementalEncoder");
pub static DECODER: TypeKey = TypeKey::new("_multibytecodec.MultibyteIncrementalDecoder");
pub static READER: TypeKey = TypeKey::new("_multibytecodec.MultibyteStreamReader");
pub static WRITER: TypeKey = TypeKey::new("_multibytecodec.MultibyteStreamWriter");

mod state;
mod stream;
use state::{ENC_METHODS, DEC_METHODS};
const NAMES: &[&str] = &["shift_jis","cp932","euc_jp","shift_jis_2004","euc_jis_2004","euc_jisx0213","shift_jisx0213","euc_kr","cp949","johab","gb2312","gbk","gb18030","hz","big5","cp950","big5hkscs","iso2022_jp","iso2022_jp_1","iso2022_jp_2","iso2022_jp_2004","iso2022_jp_3","iso2022_jp_ext","iso2022_kr"];
const MAPS: &[&[u8]] = &[
 include_bytes!("cjk/tables/shift_jis.bin"),include_bytes!("cjk/tables/cp932.bin"),include_bytes!("cjk/tables/euc_jp.bin"),include_bytes!("cjk/tables/shift_jis_2004.bin"),include_bytes!("cjk/tables/euc_jis_2004.bin"),include_bytes!("cjk/tables/euc_jisx0213.bin"),include_bytes!("cjk/tables/shift_jisx0213.bin"),include_bytes!("cjk/tables/euc_kr.bin"),include_bytes!("cjk/tables/cp949.bin"),include_bytes!("cjk/tables/johab.bin"),include_bytes!("cjk/tables/gb2312.bin"),include_bytes!("cjk/tables/gbk.bin"),include_bytes!("cjk/tables/gb18030.bin"),include_bytes!("cjk/tables/hz.bin"),include_bytes!("cjk/tables/big5.bin"),include_bytes!("cjk/tables/cp950.bin"),include_bytes!("cjk/tables/big5hkscs.bin"),include_bytes!("cjk/tables/iso2022_jp.bin"),include_bytes!("cjk/tables/iso2022_jp_1.bin"),include_bytes!("cjk/tables/iso2022_jp_2.bin"),include_bytes!("cjk/tables/iso2022_jp_2004.bin"),include_bytes!("cjk/tables/iso2022_jp_3.bin"),include_bytes!("cjk/tables/iso2022_kr.bin")];

fn field(rt: &Rt, v: Value, i: usize) -> Value { rt.fields(v).expect("codec fields").get(i) }
fn set(rt: &Rt,v:Value,i:usize,x:Value){rt.fields(v).expect("codec fields").set(rt,i,x)}
fn id(rt:&Rt,v:Value)->usize{field(rt,v,0).as_int() as usize}
fn attr(rt:&mut Rt,v:Value,n:&'static str)->PyResult<Value>{let n=intern::intern_static(rt,n)?;attribute::getattr(rt,v,n)}
fn u32at(b:&[u8],i:usize)->usize{u32::from_le_bytes(b[i..i+4].try_into().unwrap()) as usize}
fn row(b:&[u8],i:usize)->u128{u128::from_le_bytes(b[i..i+16].try_into().unwrap())}
fn lookup(b:&[u8],start:usize,count:usize,key:u128)->Option<(u128,usize)>{
 let mut lo=0;let mut hi=count;while lo<hi{let m=(lo+hi)/2;let p=start+m*49;if row(b,p+16)<key{lo=m+1}else{hi=m}}
 if lo==count{return None}let p=start+lo*49;if row(b,p)>key{return None}Some((row(b,p+33)+key-row(b,p),b[p+32] as usize))
}
fn encoded(n:usize,cp:u32)->Option<Vec<u8>>{let b=MAPS[n];let (v,w)=lookup(b,8,u32at(b,4),cp as u128)?;Some(v.to_be_bytes()[16-w..].to_vec())}
fn decoded(n:usize,b:&[u8])->Option<Vec<u32>>{let t=MAPS[n];let start=8+49*u32at(t,4);let count=u32at(t,start);let mut key=0;for x in b{key=(key<<8)|*x as u128}if let Some((v,w))=lookup(t,start+4,count,key){if w==b.len(){return Some(vec![v as u32])}}let mut p=start+4+count*49;let c=u32at(t,p);p+=4;for _ in 0..c{let w=t[p] as usize;p+=1;if &t[p..p+w]==b{return Some(vec![u32at(t,p+w) as u32,u32at(t,p+w+4) as u32])}p+=w+8}None}
fn codec(rt:&mut Rt,n:usize)->PyResult<Value>{unsafe{let vm=VmThread::from_rt(rt);let ty=vm.registered_type(&CODEC).unwrap();let v=instance::new(&mut vm.rt,ty)?;set(&vm.rt,v,0,Value::int(n as i64).unwrap());Ok(v)}}
fn pair(rt:&mut Rt,v:Value,n:usize)->PyResult<Value>{let n=int::from_i64(rt,n as i64)?;tuple::from_slice(rt,&[v,n])}
fn error(rt:&mut Rt,n:usize,encode:bool,input:Value,a:usize,b:usize,reason:&str,policy:&str)->PyResult<(Value,usize)>{let enc=string::from_str(rt,NAMES[n])?;let a=int::from_i64(rt,a as i64)?;let b=int::from_i64(rt,b as i64)?;let r=string::from_str(rt,reason)?;let cls=if encode{BuiltinType::UnicodeEncodeError}else{BuiltinType::UnicodeDecodeError};let e=typeops::call_type(rt,rt.ty(cls),&[enc,input,a,b,r],Value::NONE)?;rt.call_error_handler(policy,e)}
fn policy(rt:&mut Rt,args:&[Value],i:usize)->PyResult<Value>{let v=args.get(i).copied().unwrap_or(Value::MISSING);if v.is_missing()||v.is_none(){intern::intern_static(rt,"strict")}else if Gc::<Str>::downcast(v).is_some(){Ok(v)}else{Err(rt.raise(Exc::TypeError,"errors must be a string"))}}
fn encode(rt:&mut Rt,this:Value,args:&[Value])->PyResult<Value>{let input=repr::to_str(rt,args[0])?;let text=Gc::<Str>::downcast(input).unwrap();let p=policy(rt,args,1)?;let mut out=Vec::new();for (i,cp) in string::code_points(text).enumerate(){if let Some(b)=encoded(id(rt,this),cp){out.extend(b)}else{let (v,_)=error(rt,id(rt,this),true,input,i,i+1,"illegal multibyte sequence",&Gc::<Str>::downcast(p).unwrap().to_string())?;if let Some(b)=bytes::as_vec(v){out.extend(b)}else{for cp in string::code_points(Gc::<Str>::downcast(v).unwrap()){let b=encoded(id(rt,this),cp).ok_or_else(||rt.raise(Exc::UnicodeError,"replacement cannot be encoded"))?;out.extend(b)}}}}let out=bytes::from_bytes(rt,&out)?;pair(rt,out,string::len(text))}
fn decode(rt:&mut Rt,this:Value,args:&[Value])->PyResult<Value>{let data=buffer::to_vec(rt,args[0])?;let p=policy(rt,args,1)?;let (v,_)=decode_data(rt,id(rt,this),&data,&Gc::<Str>::downcast(p).unwrap().to_string(),true)?;pair(rt,v,data.len())}
fn decode_data(rt:&mut Rt,n:usize,data:&[u8],p:&str,final_:bool)->PyResult<(Value,usize)>{let input=bytes::from_bytes(rt,data)?;let mut out=Vec::new();let mut i=0;while i<data.len(){let mut found=false;for w in 1..=12{if i+w<=data.len(){if let Some(cp)=decoded(n,&data[i..i+w]){out.extend(cp);i+=w;found=true;break}}}if found{continue}if !final_&&data.len()-i<4{break}let (r,next)=error(rt,n,false,input,i,i+1,"illegal multibyte sequence",p)?;out.extend(string::code_points(Gc::<Str>::downcast(r).unwrap()));i=next;}Ok((string::from_code_points(rt,&out)?,i))}

fn getcodec(rt:&mut Rt,this:Value,name:Value)->PyResult<Value>{let Some(s)=Gc::<Str>::downcast(name)else{return Err(rt.raise(Exc::TypeError,"encoding name must be a string."))};let s=s.to_string();let group=attr(rt,this,"__name__")?;let g=Gc::<Str>::downcast(group).unwrap().to_string();let range=match g.as_str(){"_codecs_jp"=>0..7,"_codecs_kr"=>7..10,"_codecs_cn"=>10..14,"_codecs_tw"=>14..16,"_codecs_hk"=>16..17,_=>17..24};if let Some(i)=range.into_iter().find(|i|NAMES[*i]==s){codec(rt,i)}else{Err(rt.raise(Exc::LookupError,"no such codec is supported."))}}
pub fn init_jp(vm:&mut VmThread)->PyResult<Value>{group(vm,"_codecs_jp")}
pub fn init_kr(vm:&mut VmThread)->PyResult<Value>{group(vm,"_codecs_kr")}
pub fn init_cn(vm:&mut VmThread)->PyResult<Value>{group(vm,"_codecs_cn")}
pub fn init_tw(vm:&mut VmThread)->PyResult<Value>{group(vm,"_codecs_tw")}
pub fn init_hk(vm:&mut VmThread)->PyResult<Value>{group(vm,"_codecs_hk")}
pub fn init_iso(vm:&mut VmThread)->PyResult<Value>{group(vm,"_codecs_iso2022")}
fn group(vm:&mut VmThread,n:&'static str)->PyResult<Value>{init(vm)?;let m=module::new(vm,n)?;module::native(&mut vm.rt,m,&GET)?;Ok(m)}
pub fn init(vm:&mut VmThread)->PyResult<Value>{let m=module::new(vm,"_multibytecodec")?;for(k,n,methods)in[(&CODEC,"MultibyteCodec",CODEC_METHODS),(&ENCODER,"MultibyteIncrementalEncoder",ENC_METHODS),(&DECODER,"MultibyteIncrementalDecoder",DEC_METHODS),(&READER,"MultibyteStreamReader",stream::R),(&WRITER,"MultibyteStreamWriter",stream::W)]{let t=typeops::new_static_type(&mut vm.rt,&typeops::StaticTypeSpec{name:n,module:"_multibytecodec",doc:None,layout:instance::layout(5),flags:TypeFlags::BASE_TYPE,methods},&[])?;vm.register_type(k,t);module::add(vm,m,n,t.value(&vm.rt))?;}Ok(m)}
fn create_codec(rt:&mut Rt,_v:Value,_x:Value)->PyResult<Value>{Err(rt.raise(Exc::ValueError,"argument type invalid"))}
static CREATE:MethodDef=MethodDef::method("__create_codec",NativeFn::OneArg(create_codec));
static GET:MethodDef=MethodDef::method("getcodec",NativeFn::OneArg(getcodec));
static CODEC_METHODS:&[MethodDef]=&[MethodDef::method("encode",NativeFn::Positional{min:1,max:2,f:encode}),MethodDef::method("decode",NativeFn::Positional{min:1,max:2,f:decode})];
