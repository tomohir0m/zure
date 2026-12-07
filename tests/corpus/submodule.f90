module grid
  implicit none
  private
  public :: relax, sweeps
  integer :: sweeps = 0
  real(8) :: secret = 0
  interface
    module subroutine relax(u, n)
      integer, intent(in) :: n
      real(8), intent(inout) :: u(n)
    end subroutine
    module function norm2u(u) result(r)
      real(8), intent(in) :: u(:)
      real(8) :: r
    end function
  end interface
end module

submodule (grid) grid_impl
contains
  module subroutine relax(u, n)
    integer :: i
    do i = 2, n - 1
      u(i) = 0.5d0 * (u(i-1) + u(i+1))
    end do
    secret = norm2u(u)
    sweeps = sweeps + 1
  end subroutine

  module procedure norm2u
    r = sqrt(sum(u * u))
  end procedure
end submodule

program main
  use grid
  implicit none
  real(8) :: u(8) = [1d0, 0d0, 0d0, 0d0, 0d0, 0d0, 0d0, 1d0]
  call relax(u, 8)
  print '(2f12.6,i4)', sum(u), u(4), sweeps
end program
