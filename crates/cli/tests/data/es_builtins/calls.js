// RUN: %tiers %s
// STDOUT-FILE: calls.bun.out
const t=(f, ...a)=>{try{f(...a)}catch(e){console.log(e.constructor===ReferenceError?"RefErr":e.constructor===TypeError?"TypeErr":"other", "|", e.message)}};
t(()=>notDefined);
t(()=>notDefined4());
t((x)=>{ x(); });
t((o)=>{ o.foo(1, 2); }, {});
t((o)=>{ o.a.b(); }, {a:{}});
t((n)=>{ n(); }, null);
t((s)=>{ s(); }, "str");
t((o)=>{ o(); }, {});
t((n)=>{ n(); }, 5);
t(()=>{ Math.foo(); });
t((o)=>{ o.f(); }, {f: 1});
t((a)=>{ a[0].x(); }, [{}]);
t((o)=>{ o?.foo(); }, {});
t((o, k)=>{ o[k](1); }, {}, "z");
t((o, a)=>{ o.m(...a); }, {}, [1]);
t((f, a)=>{ f(...a); }, undefined, [1]);
t((o)=>{ o.call(); }, {});
