export class Greeter {
  constructor(private name: string) {}

  greet(): string {
    return `Hello ${this.name}`;
  }
}

export function shout(g: Greeter): string {
  return g.greet().toUpperCase();
}
