// RUN: %s
// STDOUT-FILE: main.js.out

import 'py:probe'; process.on('exit', () => console.log('exit'));
