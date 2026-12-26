import { readFileSync } from "node:fs";
import ts from "typescript";
import * as vue from "vue";

export const source = (path: string) => readFileSync(new URL(`../src/${path}`, import.meta.url), "utf8");
export const load = (code: string, dependencies: Record<string, unknown>) => {
  const { outputText } = ts.transpileModule(code, {
    compilerOptions: { target: ts.ScriptTarget.ES2020, module: ts.ModuleKind.CommonJS },
  });
  const exports = {};
  new Function("require", "exports", "window", outputText)(
    (id: string) => dependencies[id], exports, { addEventListener() {}, removeEventListener() {}, setTimeout, clearTimeout },
  );
  return exports;
};

// Render the actual template without a browser or CSS transitions.
type Element = {
  tag: string; text: string; props: Record<string, unknown>; children: Element[]; parent?: Element;
};
export const element = (tag: string, text = ""): Element => ({ tag, text, props: {}, children: [] });
export const createRenderer = (body: Element) => vue.createRenderer<Element, Element>({
  querySelector: (selector) => selector === "body" ? body : null,
  createElement: (tag) => element(tag),
  createText: (text) => element("#text", text),
  createComment: () => element("#comment"),
  patchProp: (node, key, _, value) => { node.props[key] = value; },
  setElementText: (node, text) => { node.text = text; },
  setText: (node, text) => { node.text = text; },
  insert: (node, parent, anchor) => {
    node.parent = parent;
    parent.children.splice(anchor ? parent.children.indexOf(anchor) : parent.children.length, 0, node);
  },
  remove: (node) => { if (node.parent) node.parent.children.splice(node.parent.children.indexOf(node), 1); },
  parentNode: (node) => node.parent ?? null,
  nextSibling: (node) => node.parent?.children[node.parent.children.indexOf(node) + 1] ?? null,
});
export const descendants = (node: Element): Element[] => [node, ...node.children.flatMap(descendants)];
