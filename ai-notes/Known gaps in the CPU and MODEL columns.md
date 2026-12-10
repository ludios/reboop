src/cpu.rs reads the CPU for `reboop check`; the user chose the MODEL format by examples (README.md, "In the CPU column"). Reviews (~/.ai-code-reviews/*/a2538904106b8b7ebedb002212c87b6a51c4f197 and e2437d439110ec623614fd5cdc560132c4befd8c) found these gaps, which were left open:

- 64-bit ARM, RISC-V etc.: /proc/cpuinfo doesn't have `model name`, so `cpu::read` fails, and the core count is lost with the model (`Facts::cpu` is one `Option<Cpu>`).
- AMD family 15h (FX, Opteron 62xx/63xx, A-series): Linux makes a module's two cores SMT siblings, so CPU shows half the advertised cores.
- `is_model_number` takes the first word with a digit and 3 characters or more: Hygon "C86 7185" gives "C86"; Ryzen "Z1" (2 characters) gets "?"; first-generation Core i ("i5 CPU M 520") loses the "M".
- A model without a model number shows in full after "?" (e.g. "? QEMU Virtual CPU version 2.5+"), which widens MODEL in every row.
