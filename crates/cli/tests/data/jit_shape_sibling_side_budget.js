// The 36 short base-36 spellings and 220 long ones alternate through one concat
// site. Its first hot guard installs a side and a sibling, then replaces that side
// to link to the sibling. A different guard at the same PC still needs a side.
// Include the 7/8-byte packed-class boundary so the site also has two variants
// when the short concat accepts different input lengths within a size class.
const words = [];
for (let i = 0; i < 256; i++) words.push('wwwww' + i.toString(36));
const n = +(process.argv[2] || 262144);
const dense = new Array(n).fill('');
for (let i = 0; i < 100000; i++) dense[i % n] = words[i & 255] + '-';
console.log(dense[3], dense[36], dense[99999]);
