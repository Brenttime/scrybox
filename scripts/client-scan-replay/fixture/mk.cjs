const sharp = require(process.env.HOME + '/projects/bindarr/frontend/node_modules/sharp');
(async () => { for (const [n, w] of [['a', 20], ['b', 21], ['c', 22], ['d', 23]])
  await sharp({ create: { width: w, height: 28, channels: 3, background: { r: 200, g: 180, b: 150 } } }).jpeg({ quality: 50 }).toFile(`frames/${n}.jpg`); })();
