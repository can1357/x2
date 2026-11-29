const show = (value: unknown) => console.log(JSON.stringify(value));
function Button(props: { label: string }) { return props.label; }
const x = 1;
const rest = { title: "t" };
show(<div className="a" key="k" id={x}>hi &amp; there {x} <b/> </div>);
show(<><span>a</span>text</>);
show(<Button label="go" {...rest} data-x='y' aria-hidden />);
show(<div {...rest} key="late">child</div>);
show(<ul>
  {[1, 2].map((n) => <li key={n}>item {n}</li>)}
  {/* a comment */}
</ul>);
show(<p>{...["s", "t"]}</p>);
show(<p>a&nbsp;b &lt;&gt; &#65;&#x42; &unknown; &amp</p>);
show(<svg:rect xlink:href="#r" />);
class Widget { name = "w"; render() { return <i>{this.name}</i>; } }
show(new Widget().render());
const id = <T,>(value: T) => value;
type Render = <P>(props: P) => P;
show(id(<br />));
