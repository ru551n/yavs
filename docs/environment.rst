.. _environment:

Environment variables
=====================

Every environment variable that ``yavs`` and ``vunit-yavs`` read or set. You do not need any of
them for normal use, and options on the command line win over them. A test checks this page against
the source, so a variable that is added or removed shows up here.

.. contents:: On this page
   :local:
   :depth: 2


For users
---------

Read by yavs
~~~~~~~~~~~~

.. list-table::
   :header-rows: 1
   :widths: 20 36 14 10 12 8

   * - Variable
     - Purpose
     - Values
     - Default
     - Read by
     - Since
   * - ``YAVS_STD_CACHE``
     - Where the analyzed ``std`` and ``ieee`` packages are kept, as ``--std-cache`` (:doc:`on-disk`). A store that cannot be used is error ``E0126``.
     - a directory, or ``off`` to keep them in each library
     - ``yavs/std`` in your cache directory
     - ``analyze``, ``elab``, ``run``, ``cache clean``
     - 0.9.0
   * - ``YAVS_CYCLE_CACHE_MIB``
     - The most the cycle part of a library's compilation cache (``yavs-cache/cycle``, ``--cycle``) keeps, in MiB, and with it 8 entries per MiB. At the limit older entries go; a run that had to remove an entry used in the last day, or could not store one, warns once and names this variable (:ref:`cycle-cache`). Not a whole number of at least 1 is error ``E4104``.
     - a whole number of at least 1
     - ``4096``
     - ``run``
     - 0.21.0
   * - ``YAVS_SURFER_WAIT``
     - How long, in milliseconds, a running Surfer may take to answer before ``--surfer`` says it does not answer. Any other value than a number above zero is error ``E0130``.
     - ``2000``
     - ``5000``
     - ``run``
     - 0.12.0
   * - ``YAVS_WAVE_FLUSH``
     - Also end a waveform block after this much run time, so that a killed run leaves more of the file (:doc:`waveforms`). Any other value is error ``E0801``.
     - ``5s``, ``500ms``, ``never``
     - unset: no block by the clock
     - ``run``
     - 0.9.0
   * - ``YAVS_HUGE_HEAP``
     - Set to ``0`` to not ask for transparent huge pages on the heap, at start and as it grows (:ref:`huge-pages`). Linux with glibc only; nothing is asked for unless the system's transparent huge pages are in ``madvise`` mode.
     - ``0``
     - unset: asks for them
     - every command
     - 0.9.0
   * - ``NO_COLOR``
     - When set and not empty, diagnostics have no colour. ``--color=always`` still forces it.
     - any non-empty value
     - unset
     - every command
     - 0.1.0
   * - ``XDG_CACHE_HOME``
     - Linux: the base of the default ``YAVS_STD_CACHE``. Used only when it is an absolute path.
     - a directory
     - ``$HOME/.cache``
     - ``analyze``, ``elab``, ``run``
     - 
   * - ``HOME``
     - Linux: gives the cache directory when ``XDG_CACHE_HOME`` is not usable. Neither one known is error ``E0126``.
     - a directory
     - 
     - ``analyze``, ``elab``, ``run``
     - 
   * - ``LOCALAPPDATA``
     - Windows: the base of the default ``YAVS_STD_CACHE``. Not usable is error ``E0126``.
     - a directory
     - 
     - ``analyze``, ``elab``, ``run``
     - 

VHDL code can read any variable with ``std.env.getenv`` (VHDL-2019).

``PATH`` finds ``surfer`` for ``yavs run --surfer`` and a plain library name in ``--load`` or ``--vhpi``
goes through the library search path of the operating system (``LD_LIBRARY_PATH`` on Linux).

Set by a test runner, read by yavs
~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~

``vunit-yavs`` sets these for each simulation it starts. Do not set them by hand. A value left over
from a test runner that ended is an error: unset the variable to run without it.

.. list-table::
   :header-rows: 1
   :widths: 20 36 14 10 12 8

   * - Variable
     - Purpose
     - Values
     - Default
     - Read by
     - Since
   * - ``YAVS_TOKENS``
     - The token server that lends CPU slots: with ``--threads`` above 1 the extra threads run only on tokens it lends (:doc:`threads`). A value yavs cannot read is error ``E0128`` and exit status 2. A server it cannot reach is warning ``W0118``, and the run has one thread.
     - ``PORT:SECRET``
     - unset: no server
     - ``run``
     - 0.11.0
   * - ``YAVS_CONSOLE_HOOK``
     - The console hook of a test runner, which adds commands to the console (:doc:`interactive`). A value yavs cannot use is error ``E0703``.
     - ``PORT:SECRET``
     - unset: no hook
     - ``run`` with ``--interactive``, ``--do`` or ``--dap``
     - 0.12.0

Read by vunit-yavs and VUnit
~~~~~~~~~~~~~~~~~~~~~~~~~~~~

.. list-table::
   :header-rows: 1
   :widths: 20 36 14 10 12 8

   * - Variable
     - Purpose
     - Values
     - Default
     - Read by
     - Since
   * - ``VUNIT_SIMULATOR``
     - Selects the simulator. Set it to ``yavs``; without it VUnit picks the first simulator it finds on ``PATH`` (:doc:`vunit`).
     - ``yavs``
     - first found
     - VUnit
     - 
   * - ``VUNIT_YAVS_PATH``
     - The directory of the ``yavs`` executable.
     - a directory
     - found on ``PATH``
     - VUnit, for ``vunit-yavs``
     - ``vunit-yavs`` 0.10.0
   * - ``VUNIT_YAVS_MAX_THREADS``
     - ``--yavs-max-threads``, for a run script with a command line of its own.
     - a number, at least 1, or ``auto``
     - unset
     - ``vunit-yavs``
     - 0.12.0
   * - ``VUNIT_YAVS_JOBSERVER``
     - ``off`` is ``--yavs-no-jobserver`` (no token server), for a run script with a command line of its own.
     - ``on`` or ``off``
     - ``on``
     - ``vunit-yavs``
     - 0.21.0
   * - ``VUNIT_VHDL_STANDARD``
     - The default standard of the files of a run script (:doc:`mixing-standards`).
     - ``1993``, ``2008``, ``2019``
     - ``2008``
     - VUnit
     -
   * - ``YAVS``
     - The file name of the executable to look for, read once when the package is imported.
     - a file name
     - ``yavs``
     - ``vunit-yavs``
     - ``vunit-yavs`` 0.10.0

For development and diagnostics
-------------------------------

These are for working on yavs itself and for bug reports. They may change or go away in any release
without a note. "Any value" means the variable only has to be set. "Not ``0``" means set to anything but ``0`` or the empty
string.

Diagnostics of a run
~~~~~~~~~~~~~~~~~~~~

.. list-table::
   :header-rows: 1
   :widths: 22 38 16 10 14

   * - Variable
     - Purpose
     - Values
     - Default
     - Read by
   * - ``YAVS_LOG``
     - Notes on the cache and on library locks, on standard error.
     - ``debug``
     - unset
     - every command
   * - ``YAVS_COUNTERS``
     - Prints the work counters of a run as ``counters: NAME=VALUE`` lines on standard error. ``kinds`` and ``pc`` add the calls compiled code makes into the host.
     - ``1``, ``kinds``, ``pc``
     - unset
     - ``run``
   * - ``YAVS_DUMPIR``
     - Prints the finished IR of each function when it first runs, and why a loop has no fast form.
     - any value
     - unset
     - ``run``
   * - ``YAVS_CENSUS_TOP``
     - Rows per table of the op census (a build with the ``op-census`` feature).
     - a number
     - the table's own
     - ``run``
   * - ``YAVS_VERIFY_IR``
     - Verifies every IR function at once rather than when it first runs, checks that no register is read before it is written, and verifies each function again after inlining and optimising. A check for bugs in yavs; always on in a debug build.
     - any value
     - unset
     - ``run``
   * - ``YAVS_UNIT_CHECK``
     - ``analyze`` analyzes every file a second time without the unit cache and compares the two.
     - any value
     - unset
     - ``analyze``
   * - ``YAVS_UNIT_DEBUG``
     - Prints the query runs of a failing ``YAVS_UNIT_CHECK`` comparison.
     - any value
     - unset
     - ``analyze``
   * - ``YAVS_CACHE_SALT``
     - Mixed into every cache key, so that a run does not share cache entries with other runs.
     - any text
     - empty
     - every command
   * - ``YAVS_STDLIB``
     - A directory of ``std`` and ``ieee`` sources to use instead of the built-in copy.
     - a directory
     - the built-in copy
     - every command
   * - ``YAVS_SPIN_LIMIT``
     - Jumps a process activation may take before it fails with ``E3009``. Not a positive integer is an internal error.
     - a positive integer
     - ``1000000000``
     - ``run``

Optimiser and kernel switches
~~~~~~~~~~~~~~~~~~~~~~~~~~~~~

Each one turns a fast path off or changes its threshold, to compare a run with and without it.

.. list-table::
   :header-rows: 1
   :widths: 22 38 16 10 14

   * - Variable
     - Purpose
     - Values
     - Default
     - Read by
   * - ``YAVS_NO_IROPT``
     - Turns the IR optimiser off.
     - not ``0``
     - unset
     - ``run``
   * - ``YAVS_NO_CFG``
     - Turns the control flow pass off.
     - not ``0``
     - unset
     - ``run``
   * - ``YAVS_NO_CASETAB``
     - Turns the case table pass off.
     - not ``0``
     - unset
     - ``run``
   * - ``YAVS_NO_DRIVES``
     - Turns the drive pass off.
     - not ``0``
     - unset
     - ``run``
   * - ``YAVS_NO_INLINE``
     - Turns inlining off.
     - not ``0``
     - unset
     - ``run``
   * - ``YAVS_NO_COLD``
     - Inlines no subprogram whose failing check reports (by default the reporting branch stays a call and the rest is inlined).
     - not ``0``
     - unset
     - ``run``
   * - ``YAVS_NO_WAIT_INLINE``
     - Inlines no procedure that may wait (by default a small procedure that only passes its call on to a procedure that waits is inlined).
     - not ``0``
     - unset
     - ``run``
   * - ``YAVS_NO_ARMS``
     - Turns the interpreter's arms off: the interpreter calls every subprogram that the optimised code calls (by default it runs some small ones inline where compiled code keeps the call).
     - not ``0``
     - unset
     - ``run``
   * - ``YAVS_NO_MEMO``
     - Turns the optimiser's memoisation pass off.
     - not ``0``
     - unset
     - ``run``
   * - ``YAVS_NO_PROC_OBJECTS``
     - Keeps the composite variables of processes on the heap instead of in their frames.
     - not ``0``
     - unset
     - ``run``
   * - ``YAVS_NO_SLOTS``
     - Turns the slot pass off.
     - not ``0``
     - unset
     - ``run``
   * - ``YAVS_NO_DOPES``
     - Keeps descriptors in memory: lengths, positions and slices read them there instead of
       from registers.
     - not ``0``
     - unset
     - ``run``
   * - ``YAVS_HUGE_BODY``
     - The size, in instructions, from which a process or subprogram is optimised with the cheaper
       pass set of very large bodies (no descriptor pass, no short-circuit pass of processes).
       ``1`` gives every body that set, for differential tests.
     - a number
     - 50000
     - ``run``
   * - ``YAVS_INLCMP``
     - ``off``: Cranelift code makes no compare of a drive with the current value; ``check``
       (always in a debug build): every skip made that way asks the kernel's full test and the run
       aborts on a difference.
     - ``off`` or ``check``
     - unset
     - ``run``
   * - ``YAVS_NO_FACTS``
     - Specialised copies are made without facts about the instance's signals (a measuring aid).
     - any value
     - unset
     - ``run``
   * - ``YAVS_NO_SPEC``
     - Turns per-instance copies of process code off.
     - not ``0``
     - unset
     - ``run``
   * - ``YAVS_AUTO_POLICY``
     - ``sampled``: ``--tier=auto`` on Cranelift decides by sampled time alone, as before the count rule; on every Cranelift tier, no native-frame code of ``**`` and of a layout from a run-time descriptor. For comparing the two.
     - ``sampled``
     - the count rule
     - ``run``
   * - ``YAVS_AUTO_COUNT``
     - Interpreted entries before the count rule asks for a function. A process switches to its copy after half of them, and the copy has the other half.
     - a number, at least 1
     - ``100``
     - ``run``
   * - ``YAVS_AUTO_WAIT_PAYBACK``
     - With ``--tier-compile=wait``: the part of its modelled compile time a function the count rule asks for must be seen interpreted before it compiles, in the first run of a program while it has less than a second of simulation work behind it (after that, see ``YAVS_AUTO_WAIT_LONG_FLOOR``; functions the compilation cache holds are linked as before). ``0`` compiles what is asked for at once.
     - a number
     - ``1``
     - ``run``
   * - ``YAVS_AUTO_WAIT_LONG_FLOOR``
     - With ``--tier-compile=wait``, in the first run of a program once it has a second of simulation work behind it: the part of ``YAVS_AUTO_WAIT_PAYBACK`` a process (with its copies) must still have been seen for, so a process whose time goes to the subprograms it calls does not stop the run for its compile. ``0`` compiles what is asked for from then on.
     - a number
     - ``0.1``
     - ``run``
   * - ``YAVS_AUTO_WAIT_SHARE``
     - With ``--tier-compile=wait``: the part of the simulation CPU time the compiles may take (each one priced at what it is measured to cost); a function whose compile does not fit waits.
     - a number
     - ``0.25``
     - ``run``
   * - ``YAVS_AUTO_WAIT_LONG_SHARE``
     - With ``--tier-compile=wait``: ``YAVS_AUTO_WAIT_SHARE`` once the run has a second of simulation work behind it.
     - a number
     - ``1``
     - ``run``
   * - ``YAVS_AUTO_WAIT_GAIN``
     - With ``--tier-compile=wait``, in the runs after the first: the part of a function's time its compiled code is expected to save; a function the cache does not hold compiles only when that part of its share of the rest of the run (as long as the last run), over a few runs, pays for its compile. ``0`` turns the rule off.
     - a number
     - ``0.3``
     - ``run``
   * - ``YAVS_AUTO_WAIT_SUBTREE``
     - With ``--tier-compile=wait``, in the runs after the first: the rule of ``YAVS_AUTO_WAIT_GAIN`` judges a function together with the subprograms that wait only for it (called by no compiled code), their time and their compile, so a process whose time goes to the subprograms it calls can pay for its compile. ``0`` judges each function by itself.
     - ``0`` or ``1``
     - ``1``
     - ``run``
   * - ``YAVS_AUTO_WAIT_TREE``
     - With ``--tier-compile=wait``, in the first run once it has lasted a second: a process whose compile lets the subprograms that wait only for it compile too waits until it and those subprograms ran for this many times what compiling them all costs. ``0`` judges the process by itself.
     - a number, ``0`` or more
     - ``2.5``
     - ``run``
   * - ``YAVS_AUTO_WAIT_HELD_RUNS``
     - With ``--tier-compile=wait``: after how many runs in a row in which the rule of ``YAVS_AUTO_WAIT_GAIN`` held a function back it compiles anyway (the runs a program left in its profile). Unset, it never does: a held function compiles once the time the last four runs that held it saw it in pays for its compile.
     - a number
     - unset
     - ``run``
   * - ``YAVS_AUTO_WAIT_HELD_FREE``
     - With ``--tier-compile=wait``: ``1`` lets such a function compile outside the budget of ``YAVS_AUTO_WAIT_SHARE``, ``0`` keeps it in the budget.
     - ``0`` or ``1``
     - ``1``
     - ``run``
   * - ``YAVS_AUTO_WAIT_BIG``
     - With ``--tier-compile=wait``: when above 0, the rule of ``YAVS_AUTO_WAIT_GAIN`` holds back a subprogram that compiled code calls only if its compile costs more than the rest of the run divided by this number; ``0`` holds back every function it judges not to repay (processes always).
     - a number
     - ``64``
     - ``run``
   * - ``YAVS_AUTO_WAIT_ORDER``
     - With ``--tier-compile=wait``: ``1`` compiles the functions the count rule asks for by the time seen in them per compile time, ``0`` in the order asked.
     - ``0`` or ``1``
     - ``1``
     - ``run``
   * - ``YAVS_AUTO_GATE``
     - Work of the simulation threads before the count rule compiles anything or makes a copy of a process, in the sampler's microseconds of work (16 000 instructions each, CPU microseconds where the counters are refused). What the cache holds of a program whose last run left a run-to-run profile does not wait for it.
     - a number
     - ``160000``
     - ``run``
   * - ``YAVS_AUTO_WARM_GATE``
     - Work of the last run of a program (of every thread that runs the simulation: with ``--threads``, the helper threads count while they run processes, not while they wait between batches), in microseconds of work (counted in instructions where the system gives the counter, at the rate of a settled warm run, so the default is what such a run does in 400 ms; CPU microseconds where it is refused, then ``400000``), from which a warm run links what the cache lists and makes copies before ``YAVS_AUTO_GATE``. A program stays that long while its runs do half of it. A shorter last run still links what the cache holds of the processes it found hot, and makes copies. A large number keeps the gate for the rest.
     - a number
     - ``313000``
     - ``run``
   * - ``YAVS_AUTO_GUARD_SHARE``
     - Native-frame code is suspect when the frames it leaves to the interpreter cost one part in this many of the work seen. ``0``: no guard.
     - a number
     - ``32``
     - ``run``
   * - ``YAVS_AUTO_GUARD_CALLS``
     - Calls per frame left that bring suspect native-frame code back.
     - a number
     - ``16``
     - ``run``
   * - ``YAVS_AUTO_SYNC``
     - A run waits for what the count rule asks for, so a test does not depend on when the compile ends.
     - any value
     - unset
     - ``run``
   * - ``YAVS_SPEC_AFTER``
     - Activations before a process switches to its copy. Setting it forces the switch whatever the tier compiled.
     - a number, at least 2
     - ``1024``, half of ``YAVS_AUTO_COUNT`` under the count rule
     - ``run``
   * - ``YAVS_SPEC_ALL``
     - Every process with one suspension point gets a copy, also one that reads no instance data.
     - any value
     - unset
     - ``run``
   * - ``YAVS_NO_SUBCOPY``
     - Turns copies of subprograms by the descriptors of their arguments off.
     - not ``0``
     - unset
     - ``run``
   * - ``YAVS_SUB_ALL``
     - Copies of subprograms are keyed on the descriptors of plain vectors too (a measuring aid).
     - any value
     - unset
     - ``run``
   * - ``YAVS_SUB_PER``
     - The most copies of one subprogram by the descriptors of its arguments.
     - a number
     - ``8``
     - ``run``
   * - ``YAVS_COPY_SKIP``
     - Leaves the first slots of copies empty, so every copy has another function id than in a run without it (a test aid: compiled code must not depend on copy ids).
     - a number
     - ``0``
     - ``run``
   * - ``YAVS_AUTO_CHECK_CALLS``
     - In a build with debug assertions: ``--tier=auto`` checks each answer of its map of who calls whom against the code of every function, and stops the run at a difference (a test aid).
     - set
     - unset
     - ``run``
   * - ``YAVS_SUB_SLOTS``
     - The most function slots kept for copies of subprograms.
     - a number
     - ``1024``
     - ``run``
   * - ``YAVS_SPEC_CAP``
     - Limit on copies, in percent of the shared optimised process code. ``0``: no limit.
     - a number
     - ``250``
     - ``run``
   * - ``YAVS_NO_PMEMO``
     - Turns the memo of pure function calls in the interpreter off.
     - any value
     - unset
     - ``run``
   * - ``YAVS_NO_GATHER_INTO``
     - Keeps the temporary of ``v := r`` for a record signal ``r``: the signal is read into it and copied, not read into ``v``.
     - any value
     - unset
     - ``run``
   * - ``YAVS_NO_IMAGE``
     - Turns record images off: every read of a whole record signal reads it field by field, and every assignment of a whole record signal goes to the simulation kernel field by field.
     - any value
     - unset
     - ``run``
   * - ``YAVS_IMAGE_CHECK``
     - Reads a whole record signal field by field as well as from its image, holds every assignment of a whole record signal that its image makes unnecessary against the kernel's full test, in Cranelift code too, and stops with an internal error on a difference. Always on in a debug build.
     - any value
     - unset
     - ``run``
   * - ``YAVS_IMAGE_INLINE``
     - ``off``: Cranelift code leaves whole record signal reads and whole zero-delay assignments to the host, which uses the images as before; ``noread``, ``nodrive``: only the reads or only the assignments do; ``nomiss``: an assignment that differs from the image goes to the host.
     - ``off``, ``noread``, ``nodrive`` or ``nomiss``
     - unset
     - ``run``
   * - ``YAVS_IMAGE_AFTER``
     - Reads, or zero-delay assignments, of a whole record signal by one process before it asks for an image of it.
     - a number
     - ``16``
     - ``run``
   * - ``YAVS_NO_NATIVE_IEEE``
     - Runs the ``ieee`` packages from their VHDL bodies only, without native fast paths.
     - any value
     - unset
     - ``elab``, ``run``
   * - ``YAVS_PACKS``
     - ``off`` gives every leaf a kernel signal of its own.
     - ``off``
     - on
     - ``elab``, ``run``
   * - ``YAVS_CELLS``
     - ``off`` lists the exact runs of changed elements for every waited part of a wide signal.
     - ``off``
     - on
     - ``run``
   * - ``YAVS_CODES``
     - ``all`` keeps the byte codes of every logic signal.
     - ``all``
     - unset
     - ``run``
   * - ``YAVS_LEAN_EVENTS``
     - ``off`` keeps the event history of every signal.
     - ``off``
     - on
     - ``run``
   * - ``YAVS_NO_HISTORY``
     - ``off`` keeps the event records and ``'last_value`` of a signal nothing asks them of.
     - ``off``
     - on
     - ``run``
   * - ``YAVS_IDLE_SKIP``
     - ``off`` runs every activation of a clocked process; ``check`` also runs the ones the kernel would skip and fails when one does something else.
     - ``on``, ``off``, ``check``
     - ``on``
     - ``run``
   * - ``YAVS_PROG_TABLE``
     - ``off`` evaluates every concurrent assignment that runs in the kernel operator by operator instead of looking its result up in the table built at elaboration; ``check`` does both on every run and stops with an internal error when they differ.
     - ``on``, ``off``, ``check``
     - ``on``
     - ``run``
   * - ``YAVS_WAKE_CHECK``
     - ``1``: checks every process woken at the moment a signal's value is finished against a scan of the processes waiting on that signal, and stops with an internal error on a difference.
     - ``1``
     - unset
     - ``run``
   * - ``YAVS_POOL_ALL``
     - With ``--threads`` above 1, hands every batch of two or more processes to the thread pool, whatever it is worth.
     - ``1``
     - unset
     - ``run``
   * - ``YAVS_THREADS_FLIP``
     - With ``--threads=auto``, turns the threads off and on at every check instead of judging them, so a test sees
       that no decision changes the output.
     - ``1``
     - unset
     - ``run``
   * - ``YAVS_TRACE``
     - Developers: a file to write, with ``YAVS_TRACE_SIGNALS``: at the end of each time step, every listed signal
       whose value changed, as ``time name value``.
     - ``normal.trace``
     - unset
     - ``run``
   * - ``YAVS_TRACE_SIGNALS``
     - Developers: the signals ``YAVS_TRACE`` writes, one name a line
       (``top.u1.sig``, a record field ``top.r.f``).
     - ``seeds.txt``
     - unset
     - ``run``

Compiled tiers: Cranelift
~~~~~~~~~~~~~~~~~~~~~~~~~

.. list-table::
   :header-rows: 1
   :widths: 22 38 16 10 14

   * - Variable
     - Purpose
     - Values
     - Default
     - Read by
   * - ``YAVS_CLIFT_ASM``
     - Prints the machine code of that function on standard error.
     - a function id
     - unset
     - ``run``
   * - ``YAVS_CLIFT_BLOCKCOV``
     - Measurement: generated code marks every block it enters; the run writes ``cov-<pid>.tsv`` (body, IR pc, IR block, ran, a body key that is the same in every run) into that directory. The code differs from the normal code, and inlining stops.
     - a directory
     - unset
     - ``run``
   * - ``YAVS_CLIFT_COLD``
     - Measurement: the blocks a ``YAVS_CLIFT_BLOCKCOV`` file lists as never run are laid out as cold code (after the rest of their function). Compiled code is made again, not found by its key before it is made.
     - a ``cov-<pid>.tsv`` file
     - unset
     - ``run``
   * - ``YAVS_CLIFT_CHEAP``
     - Measurement: the blocks a ``YAVS_CLIFT_BLOCKCOV`` file lists as never run get the least code: frame-mode code hands the instructions of such a block to the interpreter in one call, a native-frame variant leaves at its start. ``all`` treats every block so (but a variant's first), ``alt`` every second block; those two are test modes. Compiled code is made again, not found by its key before it is made.
     - a ``cov-<pid>.tsv`` file, ``all``, ``alt``
     - unset
     - ``run``
   * - ``YAVS_CLIFT_CHEAP_NATIVE``
     - Measurement: ``0`` keeps the full code of native-frame variants under ``YAVS_CLIFT_CHEAP`` (only frame-mode code is made cheaply).
     - ``0``
     - unset
     - ``run``
   * - ``YAVS_CLIFT_CLIF``
     - Prints the Cranelift IR of that function on standard error.
     - a function id, ``all``
     - unset
     - ``run``
   * - ``YAVS_CLIFT_CODEDIR``
     - Writes the machine code of each function into that directory.
     - a directory
     - unset
     - ``run``
   * - ``YAVS_CLIFT_DUMP``
     - Prints the IR of each function that is compiled.
     - any value
     - unset
     - ``run``
   * - ``YAVS_CLIFT_FAR``
     - ``1``: the huge-page arena goes wherever the system puts it, not next to the yavs
       executable, so compiled code calls the runtime indirectly (tests).
     - ``0``, ``1``
     - ``0``
     - ``run``
   * - ``YAVS_CLIFT_HUGE``
     - ``0``: compiled code stays out of the huge-page arena.
     - ``0``, ``1``
     - ``1``
     - ``run``
   * - ``YAVS_CLIFT_INLINE``
     - Largest body that is inlined. ``0``: none.
     - a number
     - ``150``
     - ``run``
   * - ``YAVS_CLIFT_LAYOUT_SLOTS``
     - ``--tier=auto`` also lays out the slots that cost frame memory.
     - ``1``
     - unset
     - ``run``
   * - ``YAVS_CLIFT_NATIVE``
     - ``0`` turns the native function variants off.
     - ``0``, ``1``
     - ``1``
     - ``run``
   * - ``YAVS_CLIFT_NATIVE_MAX``
     - Most native variants that are made.
     - a number
     - no limit
     - ``run``
   * - ``YAVS_CLIFT_HOLD_CHECK``
     - Every access through a held parameter region is checked against the lookup, a stale one aborts. Always on in debug builds.
     - any value
     - unset
     - ``run``
   * - ``YAVS_CLIFT_LAYOUT_CHECK``
     - Every record or array layout word that compiled code computes from a descriptor is checked against the interpreter's, a difference aborts. Always on in debug builds.
     - any value
     - unset
     - ``run``
   * - ``YAVS_CLIFT_HOLD_DROP``
     - Debug builds: held regions are not asked again after a call. For the mutation test.
     - any value
     - unset
     - ``run``
   * - ``YAVS_CLIFT_DEREF_MUTANT``
     - Debug builds: ``stale`` reuses the object of an earlier dereference whatever ran since, ``nocmp`` takes a handle read from the same variable as the same one. For the mutation test.
     - ``stale``, ``nocmp``
     - unset
     - ``run``
   * - ``YAVS_CLIFT_NO_PROOFS``
     - Arithmetic keeps its overflow tests where intervals prove them away.
     - any value
     - unset
     - ``run``
   * - ``YAVS_CLIFT_NO_SCAN``
     - Search loops run without the scan helper.
     - any value
     - unset
     - ``run``
   * - ``YAVS_CLIFT_NTAB``
     - Every call goes through the table of native functions.
     - ``1``
     - ``0``
     - ``run``
   * - ``YAVS_CLIFT_ONCE``
     - ``0``: compiled processes keep the blocks that run at most once.
     - ``0``, ``1``
     - ``1``
     - ``run``
   * - ``YAVS_CLIFT_OPT``
     - The Cranelift optimisation level.
     - ``speed``, ``none``
     - ``speed``
     - ``run``
   * - ``YAVS_CLIFT_PREKEY_CHECK``
     - Lowers the function even on a cache hit and fails when the body is not the one the cache names. On by default in a debug build.
     - not ``0``
     - unset
     - ``run``
   * - ``YAVS_CLIFT_PREKEY_DROP``
     - Debug builds, the test of the check: leaves these inputs out of the key that finds compiled code.
     - names, comma separated
     - unset
     - ``run``
   * - ``YAVS_SOPT_CHECK``
     - Does not use the stored optimised copies of the functions elaboration runs, and fails when a copy it makes is not the stored one. A check for bugs in yavs.
     - not ``0``
     - unset
     - ``elab``, ``run``
   * - ``YAVS_PDEC``
     - ``0``: the interpreter's predecoded code of each function is made in every run, and none is stored for the next run (by default a run of a cached design reads the predecoded code earlier runs stored and stores what it made that was missing).
     - ``0``
     - unset
     - ``run``
   * - ``YAVS_PDEC_CHECK``
     - Does not use the stored predecoded code, and fails when the code it makes is not the stored one. A check for bugs in yavs.
     - not ``0``
     - unset
     - ``run``
   * - ``YAVS_SREP``
     - ``0``: the calls elaboration makes always run, and nothing of them is stored for the next run (by default a run whose calls and arguments are those of an earlier run of the same design takes their results and the package state they left).
     - ``0``
     - unset
     - ``elab``, ``run``
   * - ``YAVS_SREP_CHECK``
     - Runs every call elaboration makes and fails when a result or the package state after the calls is not the one stored. A check for bugs in yavs.
     - not ``0``
     - unset
     - ``elab``, ``run``
   * - ``YAVS_CACHE_WAIT_MS``
     - How long a run waits, at most and all waits together, for another run that makes the cache entries of the same design it misses (the image and lowered entries of a design, the stored calls elaboration makes) instead of making them itself; a run that ends, killed too, lets the waiting runs go at once. ``0``: never waits.
     - milliseconds
     - ``2000``
     - ``elab``, ``run``
   * - ``YAVS_TEST_MAKER_STALL_S``
     - A test aid: the run that makes the analysis image of a design sleeps this many seconds after storing it, while it still holds the making.
     - seconds
     - unset
     - ``elab``, ``run``
   * - ``YAVS_SREP_NOW``
     - ``0``: a call during elaboration that reads ``now`` (always 0 fs then) is not stored.
     - ``0``
     - unset
     - ``elab``, ``run``
   * - ``YAVS_CLIFT_PERFMAP``
     - Writes ``/tmp/perf-<pid>.map`` for ``perf report``: one line per function of generated code, compiled or linked from the compilation cache, named ``f<id>_<process instance path>`` (``n`` native-frame code, ``c`` its adapter; ``+N`` when N more processes run the same code) or by subprogram. A file left by an earlier process with the same pid is emptied when the process starts, so the map names only this run's code. Only this variable asks for the map: ``PERF_BUILDID_DIR``, which ``perf stat`` and ``perf record`` set, does not (yavs removes it from its own environment so the JIT library does not write ``/tmp/perf-<pid>.map`` on every run). Use it with ``perf record``. The file is never removed, ``perf report`` reads it afterwards; delete it yourself. A map that cannot be written is a warning, not an error.
     - ``1``
     - ``0``
     - ``run``
   * - ``YAVS_CLIFT_PIN``
     - ``0``: the frame view is not kept in the pinned register.
     - ``0``, ``1``
     - ``1``
     - ``run``
   * - ``YAVS_CLIFT_RA``
     - The register allocator.
     - ``backtracking``, ``single_pass``
     - ``backtracking``
     - ``run``
   * - ``YAVS_CLIFT_RESULT_LEAVE``
     - Debug builds only, a test aid: compiled code that copies the result of a ``numeric_std`` or ``std_logic_1164`` operation into an element of an array of vectors from the words it computed hands every such copy to the interpreter.
     - ``1``
     - unset
     - ``run``
   * - ``YAVS_CLIFT_SHARE``
     - ``0``: compiled code is looked up in the work library's cache only, not also in the caches of the libraries the run maps (:doc:`on-disk`).
     - ``0``, ``1``
     - ``1``
     - ``run``
   * - ``YAVS_CLIFT_TRACE``
     - Prints a line for each materialised frame.
     - any value
     - unset
     - ``run``
   * - ``YAVS_CLIFT_VERIFY``
     - The Cranelift verifier.
     - ``0``, ``1``
     - ``1`` in a debug build, else ``0``
     - ``run``

Cycle mode
~~~~~~~~~~

For developers of cycle mode (:doc:`cycle-mode`); ``crates/yavs-cycle/AGENTS.md`` in the source tree says how they are
used. A value a variable does not take is error ``E4104``. Users need only ``YAVS_CYCLE_CACHE_MIB``, above.

.. list-table::
   :header-rows: 1
   :widths: 22 38 16 10 14

   * - Variable
     - Purpose
     - Values
     - Default
     - Read by
   * - ``YAVS_CYCLE_BLOCKSKIP``
     - Developers: ``off`` makes a cycle region (``--cycle``) run every clocked process of a clock at each of its edges and the logic all of them reach, as before the skip of idle clocked processes (to measure it); ``on`` keeps every clock's processes watched for the skip even where it does not pay; ``flip`` watches each clock for two edges (every second clock seven) and then runs it unwatched for three, in turn (for the tests). Another value is error E4104.
     - ``off``, ``on``, ``flip``
     - unset: each clock's processes are watched for the skip while it pays
     - ``run``
   * - ``YAVS_CYCLE_CACHE_CHECK``
     - Tests: makes again what a cycle run found in the compilation cache and stops with an internal error where it differs.
     - ``1``
     - unset
     - ``run``
   * - ``YAVS_CYCLE_CHECKS``
     - ``off`` leaves out the overflow, range and index checks of the region (results are wrong where a check would fail); ``all`` adds a pass that must change nothing; ``on`` the checks alone.
     - ``off``, ``on``, ``all``
     - checks on
     - ``run``
   * - ``YAVS_CYCLE_CHUNK``
     - The operations per compiled function of the region; a longer process is cut into parts.
     - a whole number of at least 1
     - ``4000`` with ``--two-state``, ``8000`` without
     - ``run``
   * - ``YAVS_CYCLE_DISASM``
     - Prints the machine code of the region on standard error.
     - any value
     - unset
     - ``run``
   * - ``YAVS_CYCLE_DOWNSTREAM``
     - With ``--cycle-report``: a file to write with the processes outside the region that read what it drives.
     - a file
     - unset
     - ``run``
   * - ``YAVS_CYCLE_EDGE_OUTPUTS``
     - An experiment: the region drives its outputs only at clock edges and reset changes. Results can differ.
     - ``1``
     - unset
     - ``run``
   * - ``YAVS_CYCLE_EXACT_CLOCKS``
     - Tests: keeps every copied clock a clock of its own, as in the normal mode.
     - ``1``
     - unset
     - ``run``
   * - ``YAVS_CYCLE_EXCLUDE``
     - Processes whose names hold one of these texts stay in the event kernel (to find which one makes a run differ).
     - texts, comma separated
     - none
     - ``run``
   * - ``YAVS_CYCLE_FLAGS``
     - More Cranelift settings for the region, as ``name=value`` pairs.
     - ``name=value,...``
     - unset
     - ``run``
   * - ``YAVS_CYCLE_GUARD``
     - ``all`` lets the region skip every combinational step whose inputs did not change.
     - ``all``
     - large processes only
     - ``run``
   * - ``YAVS_CYCLE_IMPORT_CHECK``
     - Tests: reads every input of the region again after each run and stops with an internal error if one differs.
     - ``1``
     - unset
     - ``run``
   * - ``YAVS_CYCLE_REGS``
     - The most words of the region its code keeps in registers at once.
     - a whole number of at least 1
     - ``256``
     - ``run``
   * - ``YAVS_CYCLE_RUNCOUNT``
     - ``off`` drops one of the rules that keep a process out (E4129). It can give wrong results.
     - ``off``
     - unset
     - ``run``
   * - ``YAVS_CYCLE_SEEDS``
     - A file to write with the signals of the processes outside the region that E4129 is about.
     - a file
     - unset
     - ``run``
   * - ``YAVS_CYCLE_SKIP_CHECK``
     - Tests: runs every process the region would skip, and with ``full`` every run again on a copy; a difference is an internal error.
     - ``1``, ``full``
     - unset
     - ``run``
   * - ``YAVS_CYCLE_STATS``
     - Prints the region's compiled functions, compile times and run counts on standard error.
     - any value
     - unset
     - ``run``
   * - ``YAVS_CYCLE_THREADS``
     - The threads the region compiles on, instead of the count of ``--threads``.
     - a whole number of at least 1
     - the count of ``--threads``
     - ``run``
   * - ``YAVS_TWO_CHECK``
     - Tests: under ``--two-state`` the interpreter checks that every operand of a logic operation of two-state code is ``0`` or ``1`` and stops with an internal error if not (debug builds always check).
     - ``1``
     - unset
     - ``run``

Compiled tiers: when to compile
~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~

.. list-table::
   :header-rows: 1
   :widths: 22 38 16 10 14

   * - Variable
     - Purpose
     - Values
     - Default
     - Read by
   * - ``YAVS_AUTO_FORCE``
     - Compiles every function of that name with at least ``min`` instructions and an id of at least ``first``.
     - ``name@min#first,...``
     - unset
     - ``run``
   * - ``YAVS_AUTO_IPUS``
     - Instructions per microsecond the policy assumes.
     - a positive number
     - ``16000``
     - ``run``
   * - ``YAVS_AUTO_MODEL``
     - Overrides parts of the policy's cost model.
     - ``KEY=VALUE/...``
     - unset
     - ``run``
   * - ``YAVS_AUTO_PRICE``
     - ``model`` counts no function as cached.
     - ``model``
     - unset
     - ``run``
   * - ``YAVS_AUTO_PROFILE``
     - ``off`` does not load the profile of the last run.
     - ``off``
     - on
     - ``run``
   * - ``YAVS_AUTO_TRACE``
     - Prints the timeline of the compile thread on standard error, and at the end of the run the function it was still compiling.
     - any value
     - unset
     - ``run``
   * - ``YAVS_FIRST_TUNE``
     - Overrides the first-level thresholds for a measurement.
     - ``KEY=N,...``
     - unset
     - ``run``

Compiled tier
~~~~~~~~~~~~~

.. list-table::
   :header-rows: 1
   :widths: 22 38 16 10 14

   * - Variable
     - Purpose
     - Values
     - Default
     - Read by
   * - ``YAVS_ELOOP_HELPER``
     - Element loops use the helper call.
     - any value
     - unset
     - ``run``
   * - ``YAVS_LLVM_ELOOP_HELPER``
     - The old name of ``YAVS_ELOOP_HELPER``, accepted for one more release. ``YAVS_ELOOP_HELPER`` wins when both are set.
     - any value
     - unset
     - ``run``

Tests and builds
~~~~~~~~~~~~~~~~

.. list-table::
   :header-rows: 1
   :widths: 22 38 16 10 14

   * - Variable
     - Purpose
     - Values
     - Default
     - Read by
   * - ``YAVS_TEST_SURFER``
     - The test of the real Surfer runs: it opens a window, so it needs a display and ``surfer`` on ``PATH``.
     - any value
     - unset
     - tests
   * - ``YAVS_BLESS``
     - Tests rewrite their expected files and the generated pages instead of comparing.
     - any value
     - unset
     - tests
   * - ``YAVS_CORPUS``
     - The directory of external corpora for the corpus tests.
     - a directory
     - per test
     - tests
   * - ``YAVS_SEM_XFAIL_WRITE``
     - Rewrites the expected-failure list of the semantic tests.
     - any value
     - unset
     - tests
   * - ``YAVS_SIM1_CMD``
     - The command line that runs a reference simulator, for an ignored test.
     - a command
     - unset
     - tests
   * - ``YAVS_PERF_PRINT``
     - The work-counter tests print every counter.
     - any value
     - unset
     - tests
   * - ``YAVS_IEEE_KEEP``
     - Directory where the ``ieee`` comparison tests keep their testbenches.
     - a directory
     - unset
     - tests
   * - ``YAVS_IEEE_SCALE``
     - Divides the iterations of the ``ieee`` comparison tests.
     - a positive number
     - ``1``
     - tests
   * - ``YAVS_IEEE_TIER``
     - The tier of the ``ieee`` comparison tests.
     - a tier
     - the build's default
     - tests
   * - ``YAVS_LIB_TEST_CHILD``
     - Set by the library tests for their child processes.
     - 
     - unset
     - tests
   * - ``YAVS_LIB_TEST_REWRITER``
     - Set by the library tests for their child processes.
     - 
     - unset
     - tests
   * - ``YAVS_HOST``
     - The host triple, from the build script.
     - 
     - set by the build
     - tests
   * - ``YAVS_TARGET``
     - The target triple, from the build script.
     - 
     - set by the build
     - tests
   * - ``YAVS_VHPI_DEF``
     - The Windows definition file of the VHPI exports, from the build script.
     - 
     - set by the build
     - tests
   * - ``YAVS_VHPI_HOST``
     - The host triple, from the build script.
     - 
     - set by the build
     - tests
   * - ``YAVS_VHPI_IMPORT_LIB``
     - The Windows import library of the VHPI exports, from the build script.
     - 
     - set by the build
     - tests
   * - ``YAVS_VHPI_TARGET``
     - The target triple, from the build script.
     - 
     - set by the build
     - tests
   * - ``YAVS_SRC_HASH``
     - A hash of all sources, from the build script; part of every cache key.
     - 
     - set by the build
     - the build

See also
--------

* :doc:`cli-reference`: every option, some of which these variables mirror.
* :doc:`on-disk`: the stores ``YAVS_STD_CACHE`` and the compile cache use.
* :doc:`threads`: the token server behind ``YAVS_TOKENS``.
* :doc:`vunit`: ``VUNIT_SIMULATOR`` and ``VUNIT_YAVS_PATH`` in a run script.
