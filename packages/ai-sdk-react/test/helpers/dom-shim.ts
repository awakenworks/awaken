type Listener = (event: FakeEvent) => void;

export class FakeEvent {
  readonly type: string;
  readonly bubbles: boolean;
  readonly cancelable: boolean;
  defaultPrevented = false;
  propagationStopped = false;
  target: FakeNode | null = null;
  currentTarget: FakeNode | null = null;

  constructor(
    type: string,
    init?: { readonly bubbles?: boolean; readonly cancelable?: boolean },
  ) {
    this.type = type;
    this.bubbles = init?.bubbles ?? true;
    this.cancelable = init?.cancelable ?? true;
  }

  preventDefault(): void {
    if (this.cancelable) this.defaultPrevented = true;
  }

  stopPropagation(): void {
    this.propagationStopped = true;
  }
}

export class FakeNode {
  readonly nodeType: number;
  readonly nodeName: string;
  ownerDocument: FakeDocument;
  parentNode: FakeNode | null = null;
  childNodes: FakeNode[] = [];
  protected bubbleListeners = new Map<string, Set<Listener>>();
  protected captureListeners = new Map<string, Set<Listener>>();

  constructor(nodeType: number, nodeName: string, ownerDocument: FakeDocument) {
    this.nodeType = nodeType;
    this.nodeName = nodeName;
    this.ownerDocument = ownerDocument;
  }

  get firstChild(): FakeNode | null {
    return this.childNodes[0] ?? null;
  }

  get lastChild(): FakeNode | null {
    return this.childNodes[this.childNodes.length - 1] ?? null;
  }

  get nextSibling(): FakeNode | null {
    if (!this.parentNode) return null;
    const idx = this.parentNode.childNodes.indexOf(this);
    return idx >= 0 ? (this.parentNode.childNodes[idx + 1] ?? null) : null;
  }

  get previousSibling(): FakeNode | null {
    if (!this.parentNode) return null;
    const idx = this.parentNode.childNodes.indexOf(this);
    return idx > 0 ? (this.parentNode.childNodes[idx - 1] ?? null) : null;
  }

  get textContent(): string {
    return this.childNodes.map((child) => child.textContent).join("");
  }

  set textContent(value: string) {
    for (const child of this.childNodes) {
      child.parentNode = null;
    }
    this.childNodes = [];
    if (value) {
      this.appendChild(this.ownerDocument.createTextNode(value));
    }
  }

  appendChild<T extends FakeNode>(child: T): T {
    if (child.parentNode) {
      child.parentNode.removeChild(child);
    }
    child.parentNode = this;
    this.childNodes.push(child);
    return child;
  }

  insertBefore<T extends FakeNode>(child: T, ref: FakeNode | null): T {
    if (!ref) return this.appendChild(child);
    if (child.parentNode) {
      child.parentNode.removeChild(child);
    }
    const idx = this.childNodes.indexOf(ref);
    child.parentNode = this;
    if (idx < 0) {
      this.childNodes.push(child);
    } else {
      this.childNodes.splice(idx, 0, child);
    }
    return child;
  }

  removeChild<T extends FakeNode>(child: T): T {
    const idx = this.childNodes.indexOf(child);
    if (idx >= 0) {
      this.childNodes.splice(idx, 1);
      child.parentNode = null;
    }
    return child;
  }

  contains(other: FakeNode | null): boolean {
    let cur: FakeNode | null = other;
    while (cur) {
      if (cur === this) return true;
      cur = cur.parentNode;
    }
    return false;
  }

  addEventListener(
    type: string,
    listener: Listener,
    options?: boolean | { readonly capture?: boolean },
  ): void {
    const capture =
      typeof options === "boolean" ? options : Boolean(options?.capture);
    const map = capture ? this.captureListeners : this.bubbleListeners;
    let set = map.get(type);
    if (!set) {
      set = new Set();
      map.set(type, set);
    }
    set.add(listener);
  }

  removeEventListener(
    type: string,
    listener: Listener,
    options?: boolean | { readonly capture?: boolean },
  ): void {
    const capture =
      typeof options === "boolean" ? options : Boolean(options?.capture);
    const map = capture ? this.captureListeners : this.bubbleListeners;
    map.get(type)?.delete(listener);
  }

  dispatchEvent(event: FakeEvent): boolean {
    event.target = event.target ?? this;
    const path: FakeNode[] = [];
    let cur: FakeNode | null = this;
    while (cur) {
      path.push(cur);
      cur = cur.parentNode;
    }
    // Capture phase (root -> target)
    for (let i = path.length - 1; i >= 0; i -= 1) {
      const node = path[i]!;
      event.currentTarget = node;
      const set = node.captureListeners.get(event.type);
      if (set) {
        for (const fn of [...set]) fn(event);
      }
      if (event.propagationStopped) return !event.defaultPrevented;
    }
    // Bubble phase (target -> root)
    for (let i = 0; i < path.length; i += 1) {
      const node = path[i]!;
      event.currentTarget = node;
      const set = node.bubbleListeners.get(event.type);
      if (set) {
        for (const fn of [...set]) fn(event);
      }
      if (!event.bubbles || event.propagationStopped) break;
    }
    return !event.defaultPrevented;
  }
}

class FakeTextNode extends FakeNode {
  private _data: string;
  constructor(data: string, ownerDocument: FakeDocument) {
    super(3, "#text", ownerDocument);
    this._data = data;
  }
  get nodeValue(): string {
    return this._data;
  }
  set nodeValue(val: string) {
    this._data = String(val);
  }
  get data(): string {
    return this._data;
  }
  set data(val: string) {
    this._data = String(val);
  }
  override get textContent(): string {
    return this._data;
  }
  override set textContent(val: string) {
    this._data = String(val);
  }
}

class FakeCommentNode extends FakeNode {
  data: string;
  constructor(data: string, ownerDocument: FakeDocument) {
    super(8, "#comment", ownerDocument);
    this.data = data;
  }
  override get textContent(): string {
    return "";
  }
}

export class FakeElement extends FakeNode {
  readonly tagName: string;
  readonly namespaceURI = "http://www.w3.org/1999/xhtml";
  readonly attributes = new Map<string, string>();
  readonly style: Record<string, string> = {};
  private _value = "";
  defaultValue = "";
  checked = false;
  disabled = false;
  type = "";
  className = "";
  oninput: Listener | null = null;
  onchange: Listener | null = null;
  onsubmit: Listener | null = null;
  onclick: Listener | null = null;

  constructor(tagName: string, ownerDocument: FakeDocument) {
    super(1, tagName.toUpperCase(), ownerDocument);
    this.tagName = tagName.toUpperCase();
  }

  get value(): string {
    return this._value;
  }

  set value(next: string) {
    this._value = String(next);
  }

  get children(): FakeElement[] {
    return this.childNodes.filter(
      (n): n is FakeElement => n instanceof FakeElement,
    );
  }

  getAttribute(name: string): string | null {
    if (name === "class") return this.className || null;
    if (name === "type" && this.type) return this.type;
    return this.attributes.get(name) ?? null;
  }

  setAttribute(name: string, value: string): void {
    const str = String(value);
    if (name === "class") this.className = str;
    if (name === "type") this.type = str;
    if (name === "disabled") this.disabled = true;
    this.attributes.set(name, str);
  }

  removeAttribute(name: string): void {
    if (name === "class") this.className = "";
    if (name === "disabled") this.disabled = false;
    this.attributes.delete(name);
  }

  hasAttribute(name: string): boolean {
    if (name === "disabled" && this.disabled) return true;
    return this.attributes.has(name);
  }

  focus(): void {
    this.ownerDocument.activeElement = this;
  }

  blur(): void {
    if (this.ownerDocument.activeElement === this) {
      this.ownerDocument.activeElement = this.ownerDocument.body;
    }
  }

  queryAll(predicate: (el: FakeElement) => boolean): FakeElement[] {
    const out: FakeElement[] = [];
    const walk = (node: FakeNode): void => {
      for (const child of node.childNodes) {
        if (child instanceof FakeElement) {
          if (predicate(child)) out.push(child);
          walk(child);
        }
      }
    };
    walk(this);
    return out;
  }

  query(predicate: (el: FakeElement) => boolean): FakeElement | undefined {
    return this.queryAll(predicate)[0];
  }
}

export class FakeDocument extends FakeNode {
  readonly defaultView: Record<string, unknown>;
  readonly documentElement: FakeElement;
  readonly body: FakeElement;
  activeElement: FakeElement | null = null;
  oninput: Listener | null = null;
  onchange: Listener | null = null;
  onsubmit: Listener | null = null;
  onclick: Listener | null = null;

  constructor(win: Record<string, unknown>) {
    super(9, "#document", null as unknown as FakeDocument);
    this.ownerDocument = this;
    this.defaultView = win;
    this.documentElement = new FakeElement("html", this);
    this.body = new FakeElement("body", this);
    this.documentElement.appendChild(this.body);
    this.appendChild(this.documentElement);
  }

  createElement(tag: string): FakeElement {
    return new FakeElement(tag, this);
  }

  createElementNS(_ns: string, tag: string): FakeElement {
    return new FakeElement(tag, this);
  }

  createTextNode(text: string): FakeTextNode {
    return new FakeTextNode(String(text), this);
  }

  createComment(text: string): FakeCommentNode {
    return new FakeCommentNode(String(text), this);
  }
}

let installedDom:
  | { document: FakeDocument; window: Record<string, unknown> }
  | undefined;

export function ensureTestDom(): FakeDocument {
  if (installedDom) return installedDom.document;
  (globalThis as Record<string, unknown>)["IS_REACT_ACT_ENVIRONMENT"] = true;
  const FakeIFrame = class {};
  const win: Record<string, unknown> = {
    Event: FakeEvent,
    CustomEvent: FakeEvent,
    HTMLElement: FakeElement,
    Element: FakeElement,
    Node: FakeNode,
    Document: FakeDocument,
    HTMLIFrameElement: FakeIFrame,
    HTMLInputElement: FakeElement,
    HTMLTextAreaElement: FakeElement,
    HTMLSelectElement: FakeElement,
    addEventListener: () => undefined,
    removeEventListener: () => undefined,
    navigator: { userAgent: "node" },
  };
  const doc = new FakeDocument(win);
  win["document"] = doc;
  win["window"] = win;

  const g = globalThis as Record<string, unknown>;
  g["window"] = win;
  g["document"] = doc;
  g["HTMLElement"] = FakeElement;
  g["Element"] = FakeElement;
  g["Node"] = FakeNode;
  g["Document"] = FakeDocument;
  g["Event"] = FakeEvent;
  g["HTMLIFrameElement"] = FakeIFrame;
  g["HTMLInputElement"] = FakeElement;
  g["HTMLTextAreaElement"] = FakeElement;
  g["HTMLSelectElement"] = FakeElement;

  installedDom = { document: doc, window: win };
  return doc;
}
