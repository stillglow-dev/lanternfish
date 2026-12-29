// Golden: every TypeScript definition form.
import { readFile as rf } from "node:fs";
function foo(): void {}
function sig(a: number): number;
interface Shape {
  area: number;
  describe(): string;
}
abstract class Base {
  abstract run(): void;
}
class Impl extends Base {
  public field: number = 1;
  run(): void {}
}
enum Color {
  Red,
  Green = 2,
}
type Alias = Shape;
namespace NS {}
module Mod {}
const arrow = (x: number) => x;
let plain = "a string";
