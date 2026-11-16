use super::*;
fn new(rt:&mut Rt,c:Value,a:&[Value])->PyResult<Value>{let co=attr(rt,c,"codec")?;let t=Gc::<Type>::downcast(c).unwrap();let v=instance::new(rt,t)?;set(rt,v,0,field(rt,co,0));let p=policy(rt,a,1)?;set(rt,v,1,p);set(rt,v,2,rt.consts.empty_bytes);set(rt,v,4,a[0]);Ok(v)}
fn stream(rt:&mut Rt,v:Value)->PyResult<Value>{Ok(field(rt,v,4))}
fn read(rt:&mut Rt,v:Value,a:&[Value])->PyResult<Value>{let s=field(rt,v,4);let f=attr(rt,s,"read")?;let b=call::call(rt,f,a,Value::NONE)?;let r=decode(rt,v,&[b,field(rt,v,1)])?;Ok(tuple::item(Gc::<tuple::Tuple>::downcast(r).unwrap(),0))}
fn line(rt:&mut Rt,v:Value,a:&[Value])->PyResult<Value>{let s=field(rt,v,4);let f=attr(rt,s,"readline")?;let b=call::call(rt,f,a,Value::NONE)?;let r=decode(rt,v,&[b,field(rt,v,1)])?;Ok(tuple::item(Gc::<tuple::Tuple>::downcast(r).unwrap(),0))}
fn lines(rt:&mut Rt,v:Value,a:&[Value])->PyResult<Value>{let r=read(rt,v,a)?;let f=attr(rt,r,"splitlines")?;call::call(rt,f,&[Value::TRUE],Value::NONE)}
fn write(rt:&mut Rt,v:Value,x:Value)->PyResult<Value>{let r=encode(rt,v,&[x,field(rt,v,1)])?;let r=tuple::item(Gc::<tuple::Tuple>::downcast(r).unwrap(),0);let f=attr(rt,field(rt,v,4),"write")?;call::call(rt,f,&[r],Value::NONE)?;Ok(Value::NONE)}
fn writes(rt:&mut Rt,v:Value,x:Value)->PyResult<Value>{let it=container::iter(rt,x)?;while let Some(x)=container::next(rt,it)?{write(rt,v,x)?;}Ok(Value::NONE)}
fn reset(rt:&mut Rt,v:Value)->PyResult<Value>{set(rt,v,2,rt.consts.empty_bytes);Ok(Value::NONE)}
pub(super) static R:&[MethodDef]=&[MethodDef::new(NativeFn::Positional{min:1,max:2,f:new}),MethodDef::method("read",NativeFn::Positional{min:0,max:1,f:read}),MethodDef::method("readline",NativeFn::Positional{min:0,max:1,f:line}),MethodDef::method("readlines",NativeFn::Positional{min:0,max:1,f:lines}),MethodDef::method("reset",NativeFn::NoArgs(reset)),MethodDef::getter("stream",stream)];
pub(super) static W:&[MethodDef]=&[MethodDef::new(NativeFn::Positional{min:1,max:2,f:new}),MethodDef::method("write",NativeFn::OneArg(write)),MethodDef::method("writelines",NativeFn::OneArg(writes)),MethodDef::method("reset",NativeFn::NoArgs(reset)),MethodDef::getter("stream",stream)];
