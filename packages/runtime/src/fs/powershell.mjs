export const powerShellLiteral = value => `'${value.replace(/['\u2018-\u201B]/g, quote => quote + quote)}'`;
