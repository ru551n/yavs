Using yavs from cocotb
======================

`cocotb <https://www.cocotb.org>`_ writes testbenches in Python. It talks to the simulator over VHPI (:doc:`vhpi`), so
yavs can run them for VHDL designs. This page says what works, what you need today and how to run a cocotb test
with a makefile or with cocotb's Python runner.

.. contents:: On this page
   :local:

Status
------

* cocotb's own regression (its test cases, examples and pytest plugin tests) passes on yavs on Linux. On Windows the jobs
  that need no ``make`` run, and pass: the ones that use the Python runner. CI runs the regression every night.
* Support is being added to cocotb itself, so that ``SIM=yavs`` works with a plain ``pip install cocotb``. Until a
  cocotb release has it, you add three small pieces yourself, as below. They are the same files cocotb would
  ship, kept in ``tools/cocotb`` of the yavs source tree.
* VHDL only: cocotb with Verilog or mixed-language sources does not run on yavs.
* The recipe below is for cocotb 2.1.0 and yavs 0.22.1 or later, and was run on Linux. It does not cover the pytest
  plugin of cocotb.

What to set up
--------------

Besides yavs on ``PATH`` (:ref:`installation`), cocotb needs:

#. cocotb itself, from pip.
#. cocotb's VHPI library for yavs, ``libcocotbvhpi_yavs``. It is cocotb's own VHPI source, compiled with a C++ compiler
   without any simulator-specific define, as the wheel has none for yavs. The source is not in the wheel, so take it
   from the matching tag of the cocotb repository, which must be the version you installed.
#. The yavs makefile ``Makefile.yavs`` (for the makefile flow), or ``yavs_runner.py`` (for the Python runner).

On Linux, in a new directory (``uv venv`` and ``uv pip`` can be ``python3 -m venv`` and ``pip``):

.. code-block:: bash

    uv venv venv && . venv/bin/activate
    uv pip install cocotb==2.1.0
    git clone --depth 1 --branch v2.1.0 https://github.com/cocotb/cocotb cocotb-src

    c++ -std=c++11 -O2 -shared -fPIC -DCOCOTBVHPI_EXPORTS -D__STDC_FORMAT_MACROS \
        -D_GLIBCXX_USE_CXX11_ABI=0 -I"$(cocotb-config --share)/include" -Icocotb-src/src/cocotb \
        cocotb-src/src/cocotb/share/lib/gpi/vhpi/*.cpp \
        -o "$(cocotb-config --lib-dir)/libcocotbvhpi_yavs.so" \
        -L"$(cocotb-config --lib-dir)" -lgpi -Wl,-rpath,'$ORIGIN'

    raw=https://raw.githubusercontent.com/ru551n/yavs/main/tools/cocotb
    curl -fsSLo "$(cocotb-config --makefiles)/simulators/Makefile.yavs" $raw/Makefile.yavs
    curl -fsSLO $raw/yavs_runner.py

``-D_GLIBCXX_USE_CXX11_ABI=0`` matches the Linux wheel of cocotb, which uses the old ``libstdc++`` string ABI. Keep
the venv active for what follows. If ``yavs`` is not on ``PATH``, set ``YAVS_BIN`` to the executable.

``python3 tools/cocotb/run.py --setup-only --dir DIR``, run from a yavs source tree, does the same into a
venv of its own (it needs ``uv`` and ``git``). It is also how CI sets up the regression, on Windows too: there it builds
the library with MSVC against import libraries it makes itself. There is no step-by-step recipe for Windows yet. Two
things matter there: the executable must keep the name ``yavs.exe``, because the library binds to it by that name,
and the build needs the MSVC tools on ``PATH``.

An example
----------

A counter and a test that resets it, lets it count five clock edges and checks the count. Put the three files in one
directory, ``counter.vhd``:

.. code-block:: vhdl

    library ieee;
    use ieee.std_logic_1164.all;
    use ieee.numeric_std.all;

    entity counter is
      port (clk, rst : in std_logic; count : out unsigned(3 downto 0));
    end entity;

    architecture rtl of counter is
      signal c : unsigned(3 downto 0) := (others => '0');
    begin
      process (clk) begin
        if rising_edge(clk) then
          if rst = '1' then c <= (others => '0'); else c <= c + 1; end if;
        end if;
      end process;
      count <= c;
    end architecture;

``test_counter.py``:

.. code-block:: python

    import cocotb
    from cocotb.clock import Clock
    from cocotb.triggers import RisingEdge, Timer


    @cocotb.test()
    async def counts_up(dut):
        cocotb.start_soon(Clock(dut.clk, 10, unit="ns").start())
        dut.rst.value = 1
        await RisingEdge(dut.clk)
        await RisingEdge(dut.clk)
        dut.rst.value = 0
        for _ in range(5):
            await RisingEdge(dut.clk)
        await Timer(1, unit="ns")
        assert dut.count.value == 5

With the makefile
~~~~~~~~~~~~~~~~~

``Makefile``:

.. code-block:: make

    SIM = yavs
    TOPLEVEL_LANG = vhdl
    TOPLEVEL = counter
    COCOTB_TEST_MODULES = test_counter
    VHDL_SOURCES = $(PWD)/counter.vhd

    include $(shell cocotb-config --makefiles)/Makefile.sim

.. code-block:: bash

    make

The makefile runs ``yavs analyze`` (VHDL-2008) into ``sim_build``, then ``yavs run`` with the VHPI library. The run
ends with cocotb's summary, and ``make`` fails when a test does:

.. code-block:: text

    ** test_counter.counts_up         PASS          61.00           0.00      97443.47  **
    ** TESTS=1 PASS=1 FAIL=0 SKIP=0                 61.00           0.00      50879.92  **

Two warnings ``VHPI: Other iterator types not implemented yet`` come first: they are cocotb's VHPI layer, which has no
drivers or loads iterators, and are not a problem of the run.

Options of ``yavs run`` go in ``SIM_ARGS`` (``make SIM_ARGS=--threads=2``), and ``yavs analyze`` takes ``COMPILE_ARGS``.
Several VHDL libraries work as in any cocotb makefile, with ``VHDL_SOURCES_<lib>`` and ``VHDL_LIB_ORDER``.

With the Python runner
~~~~~~~~~~~~~~~~~~~~~~

``run_test.py``, next to ``yavs_runner.py``:

.. code-block:: python

    from pathlib import Path

    from cocotb_tools import runner
    from yavs_runner import Yavs

    runner.SUPPORTED_RUNNERS["yavs"] = Yavs  # until cocotb lists yavs itself

    here = Path(__file__).parent
    r = runner.get_runner("yavs")
    r.build(sources=[here / "counter.vhd"], hdl_toplevel="counter", build_dir=here / "sim_build_py")
    r.test(hdl_toplevel="counter", test_module="test_counter")

.. code-block:: bash

    python run_test.py

It prints the same summary. ``build`` runs ``yavs analyze`` and ``test`` runs ``yavs run``. Extra ``yavs run``
options go in ``test_args=[...]`` of ``test``, and ``waves=True`` writes ``<toplevel>.fst`` to the build directory.

What yavs gets from cocotb
--------------------------

Both flows build the same command lines, so three options of ``yavs`` matter to a cocotb run:

* ``--vhpi=LIB``: loads ``libcocotbvhpi_yavs``, which starts cocotb. Without it the design runs and no Python does
  (:doc:`vhpi`).
* ``--resolution``: the smallest time step. The makefile passes cocotb's ``COCOTB_HDL_TIMEPRECISION`` (``1ps`` unless you
  change it, for example ``make COCOTB_HDL_TIMEPRECISION=1ns``); the runner passes the precision of ``timescale=`` when
  you give one and otherwise leaves yavs at ``fs``. Set it as fine as the delays of your design need.
* ``--map=NAME:PATH``: makes the libraries analysed earlier visible to the one being analysed or run. Both flows add
  one for every library in the build directory, so a design split over several libraries needs nothing else.

Waveforms work as in any run: ``make SIM_ARGS=--wave=counter.fst`` (:doc:`waveforms`).

See also
--------

* :doc:`vhpi`: what yavs implements of VHPI, which is what cocotb uses.
* :doc:`cli-reference`: ``--vhpi``, ``--resolution``, ``--map``, ``--wave``.
* :doc:`troubleshooting`: common problems and what to do.
