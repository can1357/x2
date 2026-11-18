//! Structural validation of the position-independent SRE instruction stream.

use super::Code;

enum Job {
    Code {
        pc: usize,
        end: usize,
        result: Option<usize>,
    },
    Conditional {
        slot: usize,
        target: usize,
        end: usize,
        result: Option<usize>,
    },
}

fn set(code: Code<'_>, mut pc: usize, end: usize) -> bool {
    while pc < end {
        let Some(op) = code.get(pc) else {
            return false;
        };
        pc += 1;
        match op {
            21 => {}
            16 => pc += 1,
            22 | 42 => pc += 2,
            8 => {
                if code.get(pc).is_none_or(|category| category > 17) {
                    return false;
                }
                pc += 1;
            }
            9 => pc += 8,
            10 => {
                let Some(blocks) = code.get(pc) else {
                    return false;
                };
                pc += 1;
                for index in 0..64 {
                    let Some(word) = code.get(pc + index) else {
                        return false;
                    };
                    if word
                        .to_ne_bytes()
                        .iter()
                        .any(|byte| u32::from(*byte) >= blocks)
                    {
                        return false;
                    }
                }
                pc += 64 + blocks as usize * 8;
            }
            _ => return false,
        }
    }
    pc == end
}

/// Checks opcode arguments, nesting, jump targets and charset storage without recursion.
pub(super) fn valid(code: Code<'_>, groups: usize) -> bool {
    if code.len() == 0 || code.get(code.len() - 1) != Some(1) {
        return false;
    }
    let mut blocks = vec![Job::Code {
        pc: 0,
        end: code.len() - 1,
        result: None,
    }];
    let mut returns = Vec::<Option<usize>>::new();
    while let Some(job) = blocks.pop() {
        let (mut pc, end, result) = match job {
            Job::Code { pc, end, result } => (pc, end, result),
            Job::Conditional {
                slot,
                target,
                end,
                result,
            } => {
                let after = returns[slot].unwrap_or(target);
                if after < target || after > end {
                    return false;
                }
                blocks.push(Job::Code {
                    pc: after,
                    end,
                    result,
                });
                if returns[slot].is_some() {
                    blocks.push(Job::Code {
                        pc: target,
                        end: after,
                        result: None,
                    });
                }
                continue;
            }
        };
        if pc > end || end >= code.len() {
            return false;
        }
        while pc < end {
            let Some(op) = code.get(pc) else {
                return false;
            };
            let at = pc;
            pc += 1;
            match op {
                0..=3 => {}
                16 | 20 | 32 | 33 | 36 | 37 | 40 | 41 => pc += 1,
                17 => {
                    if code.get(pc).is_none_or(|mark| mark as usize >= groups * 2) {
                        return false;
                    }
                    pc += 1;
                }
                6 => {
                    if code.get(pc).is_none_or(|anchor| anchor > 11) {
                        return false;
                    }
                    pc += 1;
                }
                11 | 30 | 34 | 38 => {
                    if code.get(pc).is_none_or(|group| group as usize >= groups) {
                        return false;
                    }
                    pc += 1;
                }
                13 | 31 | 35 | 39 => {
                    let Some(skip) = code.get(pc) else {
                        return false;
                    };
                    let target = pc + skip as usize;
                    if target < pc + 2
                        || target > end
                        || code.get(target - 1) != Some(0)
                        || !set(code, pc + 1, target - 1)
                    {
                        return false;
                    }
                    pc = target;
                }
                14 => {
                    let Some(skip) = code.get(pc) else {
                        return false;
                    };
                    let target = pc + skip as usize;
                    if skip < 4 || target > end {
                        return false;
                    }
                    let flags = code.get(pc + 1).unwrap_or(u32::MAX);
                    if flags & !7 != 0 || flags & 5 == 5 || flags & 2 != 0 && flags & 1 == 0 {
                        return false;
                    }
                    let mut data = pc + 4;
                    if flags & 1 != 0 {
                        let Some(length) = code.get(data) else {
                            return false;
                        };
                        let length = length as usize;
                        data += 2;
                        if data + length * 2 != target {
                            return false;
                        }
                        for i in data + length..target {
                            if code.get(i).is_none_or(|overlap| overlap as usize >= length) {
                                return false;
                            }
                        }
                    } else if flags & 4 != 0 {
                        if target <= data
                            || code.get(target - 1) != Some(0)
                            || !set(code, data, target - 1)
                        {
                            return false;
                        }
                    } else if data != target {
                        return false;
                    }
                    pc = target;
                }
                7 => {
                    let mut target = None;
                    loop {
                        let Some(skip) = code.get(pc) else {
                            return false;
                        };
                        if skip == 0 {
                            pc += 1;
                            break;
                        }
                        let branch_end = pc + skip as usize;
                        if skip < 3 || branch_end > end || code.get(branch_end - 2) != Some(15) {
                            return false;
                        }
                        let Some(jump) = code.get(branch_end - 1) else {
                            return false;
                        };
                        let destination = branch_end - 1 + jump as usize;
                        if target.is_some_and(|target| target != destination) {
                            return false;
                        }
                        target = Some(destination);
                        blocks.push(Job::Code {
                            pc: pc + 1,
                            end: branch_end - 2,
                            result: None,
                        });
                        pc = branch_end;
                    }
                    if target != Some(pc) {
                        return false;
                    }
                }
                23 | 24 | 26 | 28 | 29 => {
                    let Some(skip) = code.get(pc) else {
                        return false;
                    };
                    let target = pc + skip as usize;
                    let Some(min) = code.get(pc + 1) else {
                        return false;
                    };
                    let Some(max) = code.get(pc + 2) else {
                        return false;
                    };
                    // REPEAT's body may be empty (`(?:)+`); the *_ONE forms hold one unit.
                    let header = if op == 23 || op == 28 { 3 } else { 4 };
                    if skip < header || min > max {
                        return false;
                    }
                    if op == 23 || op == 28 {
                        if target >= end
                            || if op == 23 {
                                !matches!(code.get(target), Some(18 | 19))
                            } else {
                                code.get(target) != Some(1)
                            }
                        {
                            return false;
                        }
                        blocks.push(Job::Code {
                            pc: pc + 3,
                            end: target,
                            result: None,
                        });
                        pc = target + 1;
                    } else {
                        if target > end || code.get(target - 1) != Some(1) {
                            return false;
                        }
                        blocks.push(Job::Code {
                            pc: pc + 3,
                            end: target - 1,
                            result: None,
                        });
                        pc = target;
                    }
                }
                27 | 4 | 5 => {
                    let Some(skip) = code.get(pc) else {
                        return false;
                    };
                    let target = pc + skip as usize;
                    let header = if op == 27 { 1 } else { 2 };
                    if (skip as usize) < header + 1
                        || target > end
                        || code.get(target - 1) != Some(1)
                    {
                        return false;
                    }
                    blocks.push(Job::Code {
                        pc: pc + header,
                        end: target - 1,
                        result: None,
                    });
                    pc = target;
                }
                12 => {
                    if code.get(pc).is_none_or(|group| group as usize >= groups) {
                        return false;
                    }
                    let Some(skip) = code.get(pc + 1) else {
                        return false;
                    };
                    let target = pc + skip as usize;
                    if skip < 2 || target > end {
                        return false;
                    }
                    let slot = returns.len();
                    returns.push(None);
                    blocks.push(Job::Conditional {
                        slot,
                        target,
                        end,
                        result,
                    });
                    blocks.push(Job::Code {
                        pc: pc + 2,
                        end: target,
                        result: Some(slot),
                    });
                    pc = end;
                }
                15 => {
                    let Some(slot) = result else {
                        return false;
                    };
                    if pc + 1 != end {
                        return false;
                    }
                    let Some(skip) = code.get(pc) else {
                        return false;
                    };
                    returns[slot] = Some(pc + skip as usize);
                    pc = end;
                }
                _ => return false,
            }
            if pc <= at || pc > end {
                return false;
            }
        }
    }
    true
}
