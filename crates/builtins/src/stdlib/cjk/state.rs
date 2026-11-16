use super::*;

fn new(rt:&mut Rt,class:Value,args:&[Value])->PyResult<Value>{
 let c=attr(rt,class,"codec")?;let ty=Gc::<Type>::downcast(class).unwrap();let v=instance::new(rt,ty)?;set(rt,v,0,field(rt,c,0));let p=policy(rt,args,0)?;set(rt,v,1,p);let b=rt.consts.empty_bytes;set(rt,v,2,b);Ok(v)
}
fn reset(rt:&mut Rt,v:Value)->PyResult<Value>{set(rt,v,2,rt.consts.empty_bytes);Ok(Value::NONE)}
fn geterrors(rt:&mut Rt,v:Value)->PyResult<Value>{Ok(field(rt,v,1))}
fn seterrors(rt:&mut Rt,v:Value,x:Option<Value>)->PyResult<()>{let x=x.ok_or_else(||rt.raise(Exc::AttributeError,"can't delete attribute"))?;if Gc::<Str>::downcast(x).is_none(){return Err(rt.raise(Exc::TypeError,"errors must be a string"))}set(rt,v,1,x);Ok(())}
fn incencode(rt:&mut Rt,v:Value,args:&[Value])->PyResult<Value>{let result=encode(rt,v,&[args[0],field(rt,v,1)])?;Ok(tuple::item(Gc::<tuple::Tuple>::downcast(result).unwrap(),0))}
fn incdecode(rt:&mut Rt,v:Value,args:&[Value])->PyResult<Value>{let mut data=bytes::as_vec(field(rt,v,2)).unwrap();data.extend(buffer::to_vec(rt,args[0])?);let p=Gc::<Str>::downcast(field(rt,v,1)).unwrap();let final_=if args.len()>1{number::truthy(rt,args[1])?}else{false};let(result,n)=decode_data(rt,id(rt,v),&data,&p.to_string(),final_)?;let b=bytes::from_bytes(rt,&data[n..])?;set(rt,v,2,b);Ok(result)}
fn getstate(rt:&mut Rt,v:Value)->PyResult<Value>{pair(rt,field(rt,v,2),0)}
fn setstate(rt:&mut Rt,v:Value,state:Value)->PyResult<Value>{let t=Gc::<tuple::Tuple>::downcast(state).ok_or_else(||rt.raise(Exc::TypeError,"setstate() argument must be tuple"))?;let b=tuple::item(t,0);let d=buffer::to_vec(rt,b)?;let b=bytes::from_bytes(rt,&d)?;set(rt,v,2,b);Ok(Value::NONE)}
fn estate(_rt:&mut Rt,_v:Value)->PyResult<Value>{Ok(Value::int(0).unwrap())}
fn eset(rt:&mut Rt,_v:Value,state:Value)->PyResult<Value>{number::index(rt,state)?;Ok(Value::NONE)}
pub(super) static ENC_METHODS:&[MethodDef]=&[MethodDef::new(NativeFn::Positional{min:0,max:1,f:new}),MethodDef::method("encode",NativeFn::Positional{min:1,max:2,f:incencode}),MethodDef::method("reset",NativeFn::NoArgs(reset)),MethodDef::method("getstate",NativeFn::NoArgs(estate)),MethodDef::method("setstate",NativeFn::OneArg(eset)),MethodDef::getset("errors",geterrors,seterrors)];
pub(super) static DEC_METHODS:&[MethodDef]=&[MethodDef::new(NativeFn::Positional{min:0,max:1,f:new}),MethodDef::method("decode",NativeFn::Positional{min:1,max:2,f:incdecode}),MethodDef::method("reset",NativeFn::NoArgs(reset)),MethodDef::method("getstate",NativeFn::NoArgs(getstate)),MethodDef::method("setstate",NativeFn::OneArg(setstate)),MethodDef::getset("errors",geterrors,seterrors)];
