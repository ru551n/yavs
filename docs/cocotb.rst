Using yavs from cocotb
======================

`cocotb <https://www.cocotb.org>`_ writes testbenches in Python. It talks to the simulator over VHPI (:doc:`vhpi`), so
yavs can run them for VHDL designs. cocotb does not list yavs as a built-in simulator, so yavs ships as a cocotb
extension, the package `cocotbext-yavs <https://pypi.org/project/cocotbext-yavs/>`_. This page says how to install it,
what works and how to run a cocotb test with a makefile or with cocotb's Python runner.

.. contents:: On this page
   :local:

Install
-------

.. code-block:: bash

    pip install cocotbext-yavs

The package pins ``cocotb==2.1.0`` and carries its own VHPI library, built from cocotb's VHPI sources for that
release, so there is nothing to compile. You also need yavs 0.22.1 or later on ``PATH`` (:ref:`installation`), or
``YAVS_BIN`` set to the executable. The package is developed in `its own repository
<https://github.com/ru551n/cocotbext-yavs>`_.

What works and what does not
----------------------------

* cocotb's own regression (its test cases, examples and pytest plugin tests) passes on yavs. CI runs it every night.
* The wheels are for Linux (x86_64, aarch64) and Windows (x86_64). On other platforms there is no wheel and no VHPI
  library: the source package installs, but running a test stops with an error that says so.
* Windows has no ``make``, so only the Python runner applies there.
* VHDL only: cocotb with Verilog or mixed-language sources does not run on yavs.
* cocotb's pytest plugin cannot select yavs: ``--cocotb-simulator`` does not know it. Use the Python runner from a
  pytest test instead.
* ``make help`` is not supported by the makefile flow.

An example
----------

A counter and a test that resets it, lets it count five clock edges and checks the count. Put the files of this page in one
directory, starting with ``counter.vhd``:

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

    TOPLEVEL_LANG = vhdl
    TOPLEVEL = counter
    COCOTB_TEST_MODULES = test_counter
    VHDL_SOURCES = $(CURDIR)/counter.vhd

    include $(shell python -m cocotbext.yavs --makefile)

.. code-block:: bash

    make

Include this file where you would include cocotb's ``Makefile.sim``, and do not set ``SIM``: cocotb picks its simulator
makefile from its own install directory, which a separate package cannot add to. The makefile runs ``yavs analyze``
(VHDL-2008) into ``sim_build``, then ``yavs run`` with the VHPI library. The run ends with cocotb's summary, and
``make`` fails when a test does:

.. code-block:: text

    ** test_counter.counts_up         PASS          61.00           0.00      97443.47  **
    ** TESTS=1 PASS=1 FAIL=0 SKIP=0                 61.00           0.00      50879.92  **

Two warnings ``VHPI: Other iterator types not implemented yet`` come first: they are cocotb's VHPI layer, which has no
drivers or loads iterators, and are not a problem of the run.

The variables are those of cocotb's makefiles: ``VHDL_SOURCES``, ``VHDL_SOURCES_<lib>`` with ``VHDL_LIB_ORDER`` for
several VHDL libraries, ``TOPLEVEL_LIBRARY``, ``COMPILE_ARGS`` (options of ``yavs analyze``), ``SIM_ARGS`` and
``SIM_CMD_PREFIX``. In ``SIM_ARGS``, ``-g...`` goes to elaboration and the rest to ``yavs run``
(``make SIM_ARGS=--threads=2``).

With the Python runner
~~~~~~~~~~~~~~~~~~~~~~

``run_test.py``, next to the two files above:

.. code-block:: python

    from pathlib import Path

    from cocotbext.yavs import Yavs

    here = Path(__file__).parent
    runner = Yavs()
    runner.build(sources=[here / "counter.vhd"], hdl_toplevel="counter", build_dir=here / "sim_build_py")
    runner.test(hdl_toplevel="counter", test_module="test_counter", build_dir=here / "sim_build_py")

.. code-block:: bash

    python run_test.py

It prints the same summary. ``build`` runs ``yavs analyze`` and ``test`` runs ``yavs run``. ``parameters={...}`` become
``-g`` generics, ``test_args=[...]`` go to ``yavs run`` and ``waves=True`` writes ``<toplevel>.fst`` to the build
directory. Several ``build`` calls into one build directory work: every library already there is mapped. After
``import cocotbext.yavs``, ``cocotb_tools.runner.get_runner("yavs")`` returns the same runner.

``python -m cocotbext.yavs --vhpi-lib`` prints the path of the VHPI library, for a ``yavs run`` line of your own.

What yavs gets from cocotb
--------------------------

Both flows build the same command lines, so three options of ``yavs`` matter to a cocotb run:

* ``--vhpi=LIB``: loads the VHPI library of the package, which starts cocotb. Without it the design runs and no Python does
  (:doc:`vhpi`).
* ``--resolution``: the smallest time step. The makefile passes cocotb's ``COCOTB_HDL_TIMEPRECISION`` (``1ps`` unless you
  change it, for example ``make COCOTB_HDL_TIMEPRECISION=1ns``); the runner passes the precision of ``timescale=`` when
  you give one (``timescale=("1ns", "1ps")`` gives ``ps``) and otherwise leaves yavs at ``fs``. Set it as fine as the
  delays of your design need.
* ``--map=NAME:PATH``: makes the libraries analysed earlier visible to the one being analysed or run. Both flows add
  one for every library in the build directory, so a design split over several libraries needs nothing else.

Waveforms work as in any run: ``make SIM_ARGS=--wave=counter.fst``, or ``waves=True`` in the runner (:doc:`waveforms`).

See also
--------

* `cocotbext-yavs <https://github.com/ru551n/cocotbext-yavs>`_: the package, its source and its tests.
* :doc:`vhpi`: what yavs implements of VHPI, which is what cocotb uses.
* :doc:`cli-reference`: ``--vhpi``, ``--resolution``, ``--map``, ``--wave``.
* :doc:`troubleshooting`: common problems and what to do.
