+++
title = "Hello, OchraOS: first boot and going public"
date = 2026-11-22
description = "Why a new OS, why Rust, and why it speaks Linux."
+++

OchraOS is a hobby operating system, and today it said hello for the first time.

**Why start again?** OchraOS succeeds OxideOS, an earlier experiment in C++ that is now archived. This time the kernel is written from scratch in Rust, around one idea: instead of asking programs to be rewritten for a new system, speak the same language as Linux. A Linux program asks its kernel for things through "system calls". If OchraOS answers them the way Linux does, the same programs run unchanged, with no translation layer in between.

**Why Rust?** Rust catches whole classes of memory mistakes before the code ever runs, which matters most in the part of a system that holds the keys to everything. The few pieces of code that have to switch those checks off live in one small crate. The rest of the kernel is forbidden from doing it, and the automatic checks on every push make sure of that.

**The first boot** is humble. In an emulator (QEMU) the kernel prints a log on a serial port and ends with an ASCII drawing of Bursztyn, the ginger Maine Coon who is the system's mascot. When something goes wrong, it prints a readable crash report. The automatic test boots it three times, once normally and twice on purpose into a crash, and checks the log each time.

**Going public.** The same day, we checked the whole history for secrets, made the repository public, and locked the main branch: signed commits only, no force pushes. A lot of the code is written with an AI assistant (Claude Code). Every change is reviewed and signed off by a human who takes responsibility for it, and the commit says so in an `Assisted-by:` line.

Next: memory, interrupts and a scheduler.
