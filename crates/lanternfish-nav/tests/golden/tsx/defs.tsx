// Golden: TSX shares the TypeScript queries.
function foo(): void {}
interface Props {
  title: string;
}
const View = (p: Props) => <div className="x">{p.title}</div>;
enum Color {
  Red,
}
type Alias = Props;
