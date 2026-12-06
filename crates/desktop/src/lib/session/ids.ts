let idCounter = 1000;

// The next client-side id, prefixed by what it names.
export const uid = (prefix: string) => `${prefix}${idCounter++}`;
