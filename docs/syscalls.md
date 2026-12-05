# Syscalls Pumpkin uses

Measured on the host with `strace -f -c` against the pinned Pumpkin build (static musl), covering
startup, world generation, a Server List Ping and a clean shutdown. This list is what the kernel's
Linux ABI layer is built against; everything here is implemented in kernel/src/linux.

| syscall | calls | errors |
|---|---:|---:|
| sched_yield | 288506 | 0 |
| futex | 31100 | 4231 |
| read | 28202 | 1 |
| close | 17071 | 0 |
| lseek | 16131 | 0 |
| fstat | 13591 | 0 |
| openat | 12715 | 1757 |
| readlinkat | 7629 | 2382 |
| open | 6119 | 26 |
| fcntl | 6104 | 0 |
| mmap | 1697 | 0 |
| munmap | 1308 | 0 |
| getdents64 | 1052 | 0 |
| stat | 836 | 56 |
| rt_sigprocmask | 423 | 0 |
| epoll_pwait | 421 | 1 |
| write | 329 | 0 |
| sigaltstack | 267 | 0 |
| mprotect | 217 | 0 |
| gettid | 217 | 0 |
| clone | 108 | 0 |
| prctl | 107 | 0 |
| brk | 88 | 0 |
| mkdir | 62 | 32 |
| getrandom | 57 | 0 |
| recvfrom | 38 | 2 |
| setsockopt | 27 | 0 |
| writev | 21 | 0 |
| socket | 21 | 0 |
| epoll_ctl | 21 | 0 |
| getsockname | 14 | 0 |
| rt_sigaction | 13 | 0 |
| connect | 12 | 8 |
| recvmsg | 12 | 4 |
| sendto | 10 | 0 |
| poll | 9 | 0 |
| bind | 9 | 0 |
| sched_getaffinity | 9 | 0 |
| restart_syscall | 6 | 3 |
| getcwd | 6 | 0 |
| shutdown | 5 | 1 |
| rename | 5 | 0 |
| mremap | 4 | 0 |
| getsockopt | 4 | 0 |
| fsync | 4 | 0 |
| getpeername | 4 | 0 |
| prlimit64 | 2 | 0 |
| accept4 | 2 | 1 |
| copy_file_range | 2 | 0 |
| ioctl | 2 | 2 |
| listen | 2 | 0 |
| readlink | 2 | 0 |
| execve | 1 | 0 |
| socketpair | 1 | 0 |
| epoll_create1 | 1 | 0 |
| eventfd2 | 1 | 0 |
| rt_sigreturn | 1 | 1 |
| fchmod | 1 | 0 |
| arch_prctl | 1 | 0 |
| set_tid_address | 1 | 0 |
| chmod | 1 | 0 |

Notes:

* futex and sched_yield dominate. They come from tokio and rayon worker threads parking.
* restart_syscall and rt_sigreturn only show up because strace interrupts the process; signals are never delivered on pumpkin-os.
* The notify crate (plugin hot reload) wants inotify. pumpkin-os has it: create, delete, modify, close_write and move events, raised by the syscalls that change the tree and by writes through open files. Watches are by path, not recursive, the same as on Linux.
