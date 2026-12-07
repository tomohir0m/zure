module shapes
  implicit none
  private
  public :: shape_t, area, scale_all, counter
  type :: shape_t
    real(8) :: w = 1, h = 1
    real(8), private :: cache = 0
  contains
    procedure :: area
  end type
  integer :: counter = 0
  real(8) :: hidden = 0
contains
  real(8) function area(self)
    class(shape_t), intent(in) :: self
    area = self%w * self%h
    hidden = hidden + area
  end function

  subroutine scale_all(s, f)
    type(shape_t), intent(inout) :: s(:)
    real(8), intent(in) :: f
    integer :: i
    do i = 1, size(s)
      associate (w => s(i)%w)
        w = w * f
        if (w > 1d6) return
      end associate
    end do
    counter = counter + 1
  end subroutine
end module

module ops
  implicit none
  abstract interface
    real(8) function fn_t(y)
      real(8), intent(in) :: y
    end function
  end interface
contains
  real(8) function sq(y)
    real(8), intent(in) :: y
    sq = y * y
  end function

  subroutine apply(f, x, n)
    interface
      real(8) function f(y)
        real(8), intent(in) :: y
      end function
    end interface
    integer, intent(in) :: n
    real(8), intent(inout) :: x(n)
    integer :: i
    do i = 1, n
      x(i) = f(x(i))
    end do
  end subroutine

  subroutine relay(g, x, n)
    procedure(fn_t) :: g
    integer, intent(in) :: n
    real(8), intent(inout) :: x(n)
    call apply(g, x, n)
  end subroutine

  subroutine pick(c, x, v)
    character(*), intent(in) :: c
    real(8), intent(inout) :: x(:)
    class(*), intent(in) :: v
    if (c == 'skip  me') return
    block
      real(8) :: x
      x = 2
      if (x < 0) return
    end block
    select type (q => v)
    type is (real(8))
      x = x + q
      if (q < 0) return
    end select
  end subroutine
end module

program main
  use shapes
  use ops
  implicit none
  type(shape_t) :: s(3)
  real(8) :: x(4) = [1d0, 2d0, 3d0, 4d0]
  real(8) :: t
  integer :: i
  call scale_all(s, 2d0)
  t = 0
  do i = 1, 3
    t = t + s(i)%area()
  end do
  call relay(sq, x, 4)
  call pick('skip  me', x, 1d0)
  call pick('go', x, 0.5d0)
  print '(3f12.4,i4)', t, sum(x), x(4), counter
end program
